mod migrate;
pub mod report;

use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroUsize;

use rusqlite::types::{FromSql, FromSqlResult, ToSqlOutput, ValueRef};
use rusqlite::{params, Connection, OptionalExtension, ToSql};
use wpp::activity::Minute;
use wpp::client::{
    Stream, DeviceIdentity, Feature, FeatureId, FeatureSchedule, Record, SampleKind, Source,
    BATTERY_STATE_CHARGING,
};
use wpp::signal::{EcgMeasure, MeasureType, Recording, SampleFormat, Signal, SignalKind};
use wpp::sleep::StageWindow;
use wpp::client::Mac;
use wpp::notification_rules::{
    AppId, DailyWindow, Hours, MinuteOfDay, Rule, Schedule, SenderName, Senders, Weekdays,
};
use wpp::objects::TrackerUser;
use wpp::sport::SportId;
use wpp::track::Fix;
use wpp::units::{Duration, Edges, Hundredths, Millis, SamplingHz, UnixMillis, UnixTime};

pub use rusqlite::Error;

const LEVEL_MAX_GAP: Duration = Duration::from_millis(10 * 60 * 1000);

/// How far back a window may start and still overlap the span asked for. The
/// overlap test alone leaves `started_at` unbounded below, so SQLite walks
/// every row before the span and the cost grows with the whole history rather
/// than the span. The watch compresses idle stretches into single windows, the
/// longest seen being most of a night.
const LONGEST_WINDOW_SECS: i64 = 2 * 24 * 60 * 60;

/// The windows overlapping a span, with ?2 and ?3 the span's ends and ?4
/// LONGEST_WINDOW_SECS. One text, because a reader disagreeing with another
/// reports a night as having data and then draws it empty.
macro_rules! window_overlaps {
    () => {
        "started_at <= ?3 AND started_at >= ?2 - ?4 AND started_at + duration_secs >= ?2"
    };
}

fn replace_features(tx: &Connection, device_id: DeviceId, features: &[Feature]) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM feature WHERE device_id = ?1",
        params![device_id],
    )?;
    for feature in features {
        let (starts_at, expires_at) = match feature.schedule {
            FeatureSchedule::Permanent => (0, 0),
            FeatureSchedule::Window { start, end } => (start.0, end.0),
        };
        tx.execute(
            "INSERT INTO feature (device_id, feature_id, starts_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![device_id, feature.id.0, starts_at, expires_at],
        )?;
    }
    Ok(())
}

pub struct Store {
    conn: Connection,
}

macro_rules! row_id {
    ($($name:ident),*) => {
        $(
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
            pub struct $name(pub i64);

            impl ToSql for $name {
                fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                    Ok(ToSqlOutput::from(self.0))
                }
            }

            impl FromSql for $name {
                fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                    i64::column_result(value).map($name)
                }
            }
        )*
    };
}

row_id!(DeviceId, WorkoutId, EcgId, RuleId);

fn millis(r: &rusqlite::Row<'_>, column: usize) -> Result<UnixMillis, Error> {
    Ok(UnixMillis(r.get(column)?))
}

fn seconds(r: &rusqlite::Row<'_>, column: usize) -> Result<UnixTime, Error> {
    Ok(UnixTime(r.get(column)?))
}

fn window_length(r: &rusqlite::Row<'_>, column: usize) -> Result<Duration, Error> {
    let secs: i64 = r.get(column)?;
    if secs < 0 {
        return Err(corrupt(column, format!("window of {secs} s")));
    }
    Ok(Duration::from_secs(secs))
}

/// Anything else in a column this crate alone writes means the file is damaged.
fn corrupt(column: usize, what: impl std::fmt::Display) -> Error {
    Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Integer,
        format!("unexpected {what}").into(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SamplePoint {
    pub at: UnixMillis,
    pub value: i64,
}

impl SamplePoint {
    fn of(r: &rusqlite::Row<'_>) -> Result<SamplePoint, Error> {
        Ok(SamplePoint {
            at: millis(r, 0)?,
            value: r.get(1)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeriesPoint {
    pub at: UnixMillis,
    pub value: i64,
    pub source: Source,
}

impl SeriesPoint {
    fn of(r: &rusqlite::Row<'_>) -> Result<SeriesPoint, Error> {
        let source: i64 = r.get(2)?;
        Ok(SeriesPoint {
            at: millis(r, 0)?,
            value: r.get(1)?,
            source: Source::from_id(source).ok_or_else(|| corrupt(2, format!("source {source}")))?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChargePeriod {
    pub from: UnixMillis,
    /// None while still on the charger.
    pub to: Option<UnixMillis>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetBoundary {
    Start,
    End,
}

impl SetBoundary {
    fn id(self) -> i64 {
        match self {
            SetBoundary::Start => 0,
            SetBoundary::End => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkerRow {
    pub at: UnixMillis,
    pub boundary: SetBoundary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRule {
    pub id: RuleId,
    pub rule: Rule,
}

fn schedule_columns(schedule: Schedule) -> (Option<u8>, Option<u16>, Option<u16>) {
    match schedule {
        Schedule::Always => (None, None, None),
        Schedule::Weekly { days, hours: Hours::AllDay } => (Some(days.bits()), None, None),
        Schedule::Weekly { days, hours: Hours::Between(window) } => (
            Some(days.bits()),
            Some(window.start().get()),
            Some(window.end().get()),
        ),
    }
}

fn rule_schedule(r: &rusqlite::Row<'_>) -> Result<Schedule, Error> {
    let days: Option<u8> = r.get(2)?;
    let start: Option<u16> = r.get(3)?;
    let end: Option<u16> = r.get(4)?;
    let Some(days) = days else {
        return Ok(Schedule::Always);
    };
    let days = Weekdays::from_bits(days).map_err(|e| corrupt(2, e))?;
    let hours = match (start, end) {
        (None, None) => Hours::AllDay,
        (Some(start), Some(end)) => {
            let start = MinuteOfDay::new(start).map_err(|e| corrupt(3, e))?;
            let end = MinuteOfDay::new(end).map_err(|e| corrupt(4, e))?;
            Hours::Between(DailyWindow::new(start, end).map_err(|e| corrupt(3, e))?)
        }
        _ => return Err(corrupt(3, "a window with only one end")),
    };
    Ok(Schedule::Weekly { days, hours })
}

fn insert_senders(tx: &Connection, id: RuleId, senders: &Senders) -> Result<(), Error> {
    let Senders::Only(names) = senders else {
        return Ok(());
    };
    for name in names {
        tx.execute(
            "INSERT OR IGNORE INTO notification_rule_sender (rule_id, name) VALUES (?1, ?2)",
            params![id, name.as_str()],
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteRow {
    pub id: i64,
    pub at: UnixMillis,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EcgSummaryRow {
    pub id: EcgId,
    pub measured_at: UnixMillis,
    pub kind: SignalKind,
    pub sampling_hz: SamplingHz,
    pub sample_bytes: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcgFault {
    // The sampling rate comes off the wire unchecked, and it divides everything
    // about a recording, so a row carrying a bad one cannot be summarised.
    SamplingRate(i64),
    DeltaCoded,
    NotAnEcgSignal(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreadableEcg {
    pub id: EcgId,
    pub fault: EcgFault,
}

impl std::fmt::Display for UnreadableEcg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = self.id.0;
        match self.fault {
            EcgFault::SamplingRate(hz) => write!(f, "ecg {id} has sampling rate {hz}"),
            EcgFault::DeltaCoded => write!(f, "ecg {id} is delta coded, which nothing here decodes"),
            EcgFault::NotAnEcgSignal(kind) => write!(f, "ecg {id} has signal type {kind}"),
        }
    }
}

/// What a batch held that the store could not do justice to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreAnomaly {
    /// An end the store has no start for. The start carries the activity, so
    /// there is no row it could honestly make.
    UnstartedWorkout { started_at: UnixTime },
    /// Kept, but the readers look back only [`LONGEST_WINDOW_SECS`] for a window
    /// overlapping their span, so a longer one is missing from any span that
    /// does not contain its start.
    OverlongWindow { started_at: UnixTime, duration: Duration },
}

impl std::fmt::Display for StoreAnomaly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreAnomaly::UnstartedWorkout { started_at } => {
                write!(f, "a workout started at {} ended with no start on file", started_at.0)
            }
            StoreAnomaly::OverlongWindow { started_at, duration } => write!(
                f,
                "the activity window at {} lasts {} s, longer than reads look back",
                started_at.0,
                duration.as_millis() / 1000
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcgListing {
    pub rows: Vec<EcgSummaryRow>,
    pub unreadable: Vec<UnreadableEcg>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredEcg {
    pub measured_at: UnixMillis,
    pub recording: Recording,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AfibEpisodeRow {
    pub id: i64,
    pub measured_at: UnixMillis,
    pub duration: Duration,
    /// The type-139 measure as sent, absent when the episode carried none.
    pub verdict: Option<i64>,
    /// StoredMeasureMeta.attrib, absent on rows kept before it was.
    pub attrib: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AfibReadingRow {
    pub id: i64,
    pub measured_at: UnixMillis,
    pub duration: Duration,
    pub sampling_hz: i64,
    pub sample_bytes: i64,
    pub samples: Vec<u8>,
    pub attrib: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreadableReading {
    pub id: i64,
    pub sampling_hz: i64,
    pub sample_bytes: i64,
}

impl std::fmt::Display for UnreadableReading {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "afib reading {} has sample size {} at sampling rate {}",
            self.id, self.sample_bytes, self.sampling_hz
        )
    }
}

impl AfibReadingRow {
    // Only a reading with beats in it needs these: an empty one legitimately
    // has neither, so the row cannot be refused when it is read.
    pub fn intervals(&self) -> Result<Vec<Millis>, UnreadableReading> {
        let size = usize::try_from(self.sample_bytes).ok().and_then(NonZeroUsize::new);
        let hz = u16::try_from(self.sampling_hz).ok().and_then(SamplingHz::new);
        let (Some(size), Some(hz)) = (size, hz) else {
            return Err(UnreadableReading {
                id: self.id,
                sampling_hz: self.sampling_hz,
                sample_bytes: self.sample_bytes,
            });
        };
        Ok(wpp::signal::beat_intervals_ms(&self.samples, size, hz)
            .into_iter()
            .map(|ms| Millis(ms as f64))
            .collect())
    }
}

pub struct ActiveWorkout {
    pub id: WorkoutId,
    pub started_at: UnixTime,
    pub subcategory: i64,
}

pub struct WorkoutRow {
    pub id: WorkoutId,
    pub started_at: UnixTime,
    pub ended_at: Option<UnixTime>,
    pub subcategory: i64,
}

impl ActiveWorkout {
    pub fn sport(&self) -> SportId {
        SportId(self.subcategory as u32)
    }
}

impl WorkoutRow {
    pub fn sport(&self) -> SportId {
        SportId(self.subcategory as u32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trim {
    Applied,
    OutsideSession,
}

impl Store {
    pub fn open(path: &str) -> Result<Store, Error> {
        let conn = Connection::open(path)?;
        Store::prepare(conn)
    }

    pub fn open_in_memory() -> Result<Store, Error> {
        Store::prepare(Connection::open_in_memory()?)
    }

    fn prepare(conn: Connection) -> Result<Store, Error> {
        // The database lives on shared storage, which is FUSE-backed and cannot
        // be relied on to mmap the -shm file WAL normally needs. Taking the
        // exclusive lock first keeps that index in heap memory instead, at the
        // cost of allowing only this one connection for as long as it is open.
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate::run(&conn)?;
        Ok(Store { conn })
    }

    /// The one device a copy of the database is about, for tools reading it.
    pub fn first_device(&self) -> Result<Option<DeviceId>, Error> {
        self.conn
            .query_row("SELECT id FROM device ORDER BY id LIMIT 1", [], |r| r.get(0))
            .optional()
    }

    pub fn device(&self, mac: &Mac) -> Result<DeviceId, Error> {
        self.conn.execute(
            "INSERT OR IGNORE INTO device (mac) VALUES (?1)",
            params![mac.as_str()],
        )?;
        self.conn
            .query_row("SELECT id FROM device WHERE mac = ?1", params![mac.as_str()], |r| {
                r.get(0)
            })
    }

    pub fn identity(&self, device_id: DeviceId) -> Result<Option<DeviceIdentity>, Error> {
        self.conn
            .query_row(
                "SELECT name, firmware, bootloader, hardware, rescue
                   FROM device WHERE id = ?1 AND firmware IS NOT NULL",
                params![device_id],
                |r| {
                    Ok(DeviceIdentity {
                        name: r.get(0)?,
                        firmware: r.get(1)?,
                        bootloader: r.get(2)?,
                        hardware: r.get(3)?,
                        rescue: r.get(4)?,
                    })
                },
            )
            .optional()
    }

    pub fn watch_user(&self, device_id: DeviceId) -> Result<Option<TrackerUser>, Error> {
        self.conn
            .query_row(
                "SELECT user_id, weight, height, gender, birth, first_name
                   FROM watch_user WHERE device_id = ?1",
                params![device_id],
                |r| {
                    Ok(TrackerUser {
                        id: r.get(0)?,
                        weight: r.get(1)?,
                        height: r.get(2)?,
                        gender: r.get(3)?,
                        birth: r.get(4)?,
                        first_name: r.get(5)?,
                    })
                },
            )
            .optional()
    }

    /// The watch cannot be asked what it is running, so a device that has never
    /// been told anything is given the defaults here rather than being left
    /// with whatever a previous owner of the pairing set.
    pub fn features_or_seed(
        &mut self,
        device_id: DeviceId,
        defaults: &[Feature],
    ) -> Result<Vec<Feature>, Error> {
        let seeded: bool = self.conn.query_row(
            "SELECT features_seeded FROM device WHERE id = ?1",
            params![device_id],
            |r| r.get(0),
        )?;
        if seeded {
            return self.features(device_id);
        }
        let tx = self.conn.transaction()?;
        replace_features(&tx, device_id, defaults)?;
        tx.execute(
            "UPDATE device SET features_seeded = 1 WHERE id = ?1",
            params![device_id],
        )?;
        tx.commit()?;
        self.features(device_id)
    }

    pub fn features(&self, device_id: DeviceId) -> Result<Vec<Feature>, Error> {
        self.conn
            .prepare(
                "SELECT feature_id, starts_at, expires_at
                   FROM feature WHERE device_id = ?1 ORDER BY feature_id",
            )?
            .query_map(params![device_id], |r| {
                let (id, starts_at, expires_at): (u16, i64, i64) =
                    (r.get(0)?, r.get(1)?, r.get(2)?);
                Ok(Feature {
                    id: FeatureId(id),
                    schedule: match expires_at {
                        0 => FeatureSchedule::Permanent,
                        end => FeatureSchedule::Window {
                            start: UnixTime(starts_at),
                            end: UnixTime(end),
                        },
                    },
                })
            })?
            .collect()
    }

    /// The write the watch takes carries the whole set, so this replaces rather
    /// than merges: the table has to be able to say a feature is off.
    pub fn set_features(&mut self, device_id: DeviceId, features: &[Feature]) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        replace_features(&tx, device_id, features)?;
        tx.commit()
    }

    pub fn store(
        &mut self,
        device_id: DeviceId,
        records: &[Record],
    ) -> Result<Vec<StoreAnomaly>, Error> {
        let records = thin_levels(self.newest_levels(device_id, records)?, records);
        let mut anomalies = Vec::new();
        let tx = self.conn.transaction()?;
        for record in records {
            match record {
                Record::Sample {
                    measured_at,
                    kind,
                    value,
                    quality,
                    source,
                    window_secs,
                    context,
                } => {
                    tx.execute(
                        "INSERT INTO sample
                             (device_id, measured_at, kind, source, value, quality,
                              window_secs, context)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                         ON CONFLICT DO NOTHING",
                        params![
                            device_id,
                            measured_at.0,
                            kind.id(),
                            source.id(),
                            value,
                            quality,
                            window_secs,
                            context
                        ],
                    )?;
                }
                Record::WorkoutStarted {
                    started_at,
                    subcategory,
                } => {
                    tx.execute(
                        "INSERT INTO workout (device_id, started_at, subcategory)
                         VALUES (?1, ?2, ?3)
                         ON CONFLICT DO NOTHING",
                        params![device_id, started_at.0, subcategory],
                    )?;
                }
                Record::WorkoutEnded {
                    started_at,
                    ended_at,
                    paused_secs,
                } => {
                    let ended = tx.execute(
                        "UPDATE workout SET ended_at = ?3, paused_secs = ?4
                          WHERE device_id = ?1 AND started_at = ?2",
                        params![device_id, started_at.0, ended_at.0, paused_secs],
                    )?;
                    if ended == 0 {
                        anomalies.push(StoreAnomaly::UnstartedWorkout { started_at: *started_at });
                    }
                }
                Record::WorkoutDropped { started_at } => {
                    tx.execute(
                        "DELETE FROM workout WHERE device_id = ?1 AND started_at = ?2",
                        params![device_id, started_at.0],
                    )?;
                }
                Record::Activity(minute) => {
                    if minute.duration > Duration::from_secs(LONGEST_WINDOW_SECS) {
                        anomalies.push(StoreAnomaly::OverlongWindow {
                            started_at: minute.at,
                            duration: minute.duration,
                        });
                    }
                    tx.execute(
                        "INSERT INTO activity_minute (device_id, started_at, duration_secs,
                             steps, distance, ascent, descent, calories, met,
                             walk_level, run_level, reco_v1, reco_v2, sleep_level)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT (device_id, started_at) DO UPDATE SET
                             steps       = COALESCE(excluded.steps,       steps),
                             distance    = COALESCE(excluded.distance,    distance),
                             ascent      = COALESCE(excluded.ascent,      ascent),
                             descent     = COALESCE(excluded.descent,     descent),
                             calories    = COALESCE(excluded.calories,    calories),
                             met         = COALESCE(excluded.met,         met),
                             walk_level  = COALESCE(excluded.walk_level,  walk_level),
                             run_level   = COALESCE(excluded.run_level,   run_level),
                             reco_v1     = COALESCE(excluded.reco_v1,     reco_v1),
                             reco_v2     = COALESCE(excluded.reco_v2,     reco_v2),
                             sleep_level = COALESCE(excluded.sleep_level, sleep_level)",
                        params![
                            device_id,
                            minute.at.0,
                            minute.duration.as_secs(),
                            minute.steps,
                            minute.distance.map(Hundredths::raw),
                            minute.ascent.map(Hundredths::raw),
                            minute.descent.map(Hundredths::raw),
                            minute.calories.map(Hundredths::raw),
                            minute.met.map(Hundredths::raw),
                            minute.walk_level,
                            minute.run_level,
                            minute.reco_v1,
                            minute.reco_v2,
                            minute.sleep_level,
                        ],
                    )?;
                }
                Record::Ecg { measured_at, signal } => {
                    store_ecg(&tx, device_id, *measured_at, signal)?
                }
                Record::PpgAfib {
                    measured_at,
                    signal,
                } => store_kept(&tx, KeptTable::AfibEpisode, device_id, *measured_at, signal)?,
                Record::Spo2Check {
                    measured_at,
                    signal,
                } => store_kept(&tx, KeptTable::Spo2Check, device_id, *measured_at, signal)?,
                Record::User(profile) => {
                    tx.execute(
                        "INSERT INTO watch_user
                             (device_id, user_id, weight, height, gender, birth, first_name)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT (device_id) DO UPDATE SET
                             user_id = excluded.user_id, weight = excluded.weight,
                             height = excluded.height, gender = excluded.gender,
                             birth = excluded.birth, first_name = excluded.first_name",
                        params![
                            device_id,
                            profile.id,
                            profile.weight,
                            profile.height,
                            profile.gender,
                            profile.birth,
                            profile.first_name,
                        ],
                    )?;
                }
                Record::Identity(identity) => {
                    tx.execute(
                        "UPDATE device
                            SET name = ?2, firmware = ?3,
                                bootloader = ?4, hardware = ?5, rescue = ?6
                          WHERE id = ?1",
                        params![
                            device_id,
                            identity.name,
                            identity.firmware,
                            identity.bootloader,
                            identity.hardware,
                            identity.rescue,
                        ],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(anomalies)
    }

    fn newest_levels(
        &self,
        device_id: DeviceId,
        records: &[Record],
    ) -> Result<HashMap<i64, (i64, i64)>, Error> {
        let kinds: BTreeSet<i64> = records
            .iter()
            .filter_map(|record| match record {
                Record::Sample {
                    kind,
                    source: Source::Live,
                    ..
                } if kind.is_level() => Some(kind.id()),
                _ => None,
            })
            .collect();

        let mut newest = HashMap::new();
        for kind in kinds {
            let last = self
                .conn
                .query_row(
                    "SELECT measured_at, value FROM sample
                      WHERE device_id = ?1 AND kind = ?2 AND source = ?3
                      ORDER BY measured_at DESC LIMIT 1",
                    params![device_id, kind, Source::Live.id()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some(row) = last {
                newest.insert(kind, row);
            }
        }
        Ok(newest)
    }

    pub fn store_undecoded(
        &self,
        device_id: DeviceId,
        received_at: UnixMillis,
        command: Option<u16>,
        payload: &[u8],
        splice_at: Option<i64>,
    ) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO undecoded_frame (device_id, received_at, command, payload, splice_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![device_id, received_at.0, command, payload, splice_at],
        )?;
        Ok(())
    }

    pub fn watermarks(
        &self,
        device_id: DeviceId,
        categories: &[Stream],
    ) -> Result<Vec<(Stream, UnixTime)>, Error> {
        categories
            .iter()
            .map(|category| {
                let at: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT synced_through FROM sync_state
                          WHERE device_id = ?1 AND category = ?2",
                        params![device_id, category.code()],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok((*category, UnixTime(at.unwrap_or(0))))
            })
            .collect()
    }

    pub fn set_watermarks(
        &self,
        device_id: DeviceId,
        watermarks: &[(Stream, UnixTime)],
    ) -> Result<(), Error> {
        let tx = self.conn.unchecked_transaction()?;
        for (category, through) in watermarks {
            self.set_watermark(device_id, *category, *through)?;
        }
        tx.commit()
    }

    pub fn set_watermark(
        &self,
        device_id: DeviceId,
        category: Stream,
        through: UnixTime,
    ) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO sync_state (device_id, category, synced_through)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (device_id, category)
             DO UPDATE SET synced_through = max(synced_through, ?3)",
            params![device_id, category.code(), through.0],
        )?;
        Ok(())
    }

    pub fn latest(&self, device_id: DeviceId, kind: SampleKind) -> Result<Option<SamplePoint>, Error> {
        self.conn
            .query_row(
                "SELECT measured_at, value FROM sample
                  WHERE device_id = ?1 AND kind = ?2
                  ORDER BY measured_at DESC LIMIT 1",
                params![device_id, kind.id()],
                SamplePoint::of,
            )
            .optional()
    }

    /// Distinct hours of each window holding a sample of the kind: a count
    /// of how long something was measured that the sampling rate does not
    /// move, where a count of samples would read a 1 Hz workout as a day of
    /// wearing.
    pub fn windowed_hours(
        &self,
        device_id: DeviceId,
        kind: SampleKind,
        edges: &Edges,
    ) -> Result<Vec<u32>, Error> {
        let Some((first, last)) = edges.span() else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare(
            "SELECT MIN(measured_at), MAX(measured_at) FROM sample
              WHERE device_id = ?1 AND kind = ?4
                AND measured_at >= ?2 AND measured_at < ?3
              GROUP BY measured_at / 3600000",
        )?;
        let rows = stmt.query_map(params![device_id, first.0, last.0, kind.id()], |r| {
            Ok((UnixMillis(r.get(0)?), UnixMillis(r.get(1)?)))
        })?;

        // Edges need not fall on the hour, in a half-hour zone none do, so an
        // hour with samples either side of one counts towards both windows.
        let mut found = vec![0; edges.windows()];
        for row in rows {
            let (earliest, latest) = row?;
            let opened = edges.window_of(earliest);
            let closed = edges.window_of(latest);
            if let Some(window) = opened {
                found[window] += 1;
            }
            if let Some(window) = closed.filter(|window| Some(*window) != opened) {
                found[window] += 1;
            }
        }
        Ok(found)
    }

    /// The largest value in each window between consecutive edges. Reads the
    /// samples themselves rather than [`Store::series`], whose bucketing may
    /// drop the peak a window is being asked for.
    pub fn windowed_max(
        &self,
        device_id: DeviceId,
        kind: SampleKind,
        edges: &Edges,
    ) -> Result<Vec<Option<i64>>, Error> {
        let Some((first, last)) = edges.span() else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare(
            "SELECT measured_at, value FROM sample
              WHERE device_id = ?1 AND kind = ?4
                AND measured_at >= ?2 AND measured_at < ?3
              ORDER BY measured_at",
        )?;
        let rows = stmt.query_map(params![device_id, first.0, last.0, kind.id()], SamplePoint::of)?;

        let mut found = vec![None; edges.windows()];
        for row in rows {
            let point = row?;
            if let Some(window) = edges.window_of(point.at) {
                found[window] =
                    Some(found[window].map_or(point.value, |seen: i64| seen.max(point.value)));
            }
        }
        Ok(found)
    }

    pub fn series(
        &self,
        device_id: DeviceId,
        kind: SampleKind,
        from: UnixMillis,
        to: UnixMillis,
        max_points: u32,
    ) -> Result<Vec<SeriesPoint>, Error> {
        let total: i64 = self.conn.query_row(
            "SELECT count(*) FROM sample
              WHERE device_id = ?1 AND kind = ?4 AND measured_at BETWEEN ?2 AND ?3",
            params![device_id, from.0, to.0, kind.id()],
            |r| r.get(0),
        )?;

        let max_points = max_points.max(2) as i64;
        if total <= max_points {
            let mut stmt = self.conn.prepare(
                "SELECT measured_at, value, source FROM sample
                  WHERE device_id = ?1 AND kind = ?4 AND measured_at BETWEEN ?2 AND ?3
                  ORDER BY measured_at",
            )?;
            let rows = stmt.query_map(params![device_id, from.0, to.0, kind.id()], SeriesPoint::of)?;
            let inside = rows.collect::<Result<Vec<_>, _>>()?;
            return self.with_neighbours(device_id, kind, from, to, inside);
        }

        let buckets = max_points / 2;
        let width = ((to - from).as_millis() / buckets).max(1);
        let mut stmt = self.conn.prepare(
            "SELECT measured_at, value, source FROM sample
              WHERE device_id = ?1 AND kind = ?5 AND measured_at BETWEEN ?2 AND ?3
                AND (measured_at, value) IN (
                    SELECT measured_at, min(value) FROM sample
                     WHERE device_id = ?1 AND kind = ?5 AND measured_at BETWEEN ?2 AND ?3
                     GROUP BY (measured_at - ?2) / ?4
                    UNION ALL
                    SELECT measured_at, max(value) FROM sample
                     WHERE device_id = ?1 AND kind = ?5 AND measured_at BETWEEN ?2 AND ?3
                     GROUP BY (measured_at - ?2) / ?4
                )
              ORDER BY measured_at",
        )?;
        let rows = stmt.query_map(params![device_id, from.0, to.0, width, kind.id()], SeriesPoint::of)?;
        let inside = rows.collect::<Result<Vec<_>, _>>()?;
        self.with_neighbours(device_id, kind, from, to, inside)
    }

    fn with_neighbours(
        &self,
        device_id: DeviceId,
        kind: SampleKind,
        from: UnixMillis,
        to: UnixMillis,
        inside: Vec<SeriesPoint>,
    ) -> Result<Vec<SeriesPoint>, Error> {
        let before = self
            .conn
            .query_row(
                "SELECT measured_at, value, source FROM sample
                  WHERE device_id = ?1 AND kind = ?2 AND measured_at < ?3
                  ORDER BY measured_at DESC LIMIT 1",
                params![device_id, kind.id(), from.0],
                SeriesPoint::of,
            )
            .optional()?;
        let after = self
            .conn
            .query_row(
                "SELECT measured_at, value, source FROM sample
                  WHERE device_id = ?1 AND kind = ?2 AND measured_at > ?3
                  ORDER BY measured_at ASC LIMIT 1",
                params![device_id, kind.id(), to.0],
                SeriesPoint::of,
            )
            .optional()?;

        let mut out = Vec::with_capacity(inside.len() + 2);
        out.extend(before);
        out.extend(inside);
        out.extend(after);
        Ok(out)
    }

    pub fn samples_between(
        &self,
        device_id: DeviceId,
        kind: SampleKind,
        from: UnixMillis,
        to: UnixMillis,
    ) -> Result<Vec<SamplePoint>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT measured_at, value FROM sample
              WHERE device_id = ?1 AND kind = ?2 AND measured_at BETWEEN ?3 AND ?4
              ORDER BY measured_at",
        )?;
        let rows = stmt.query_map(params![device_id, kind.id(), from.0, to.0], SamplePoint::of)?;
        rows.collect()
    }

    /// The value of `kind` logged closest to `at`, within `within` of it.
    pub fn nearest_sample(
        &self,
        device_id: DeviceId,
        kind: SampleKind,
        at: UnixMillis,
        within: Duration,
    ) -> Result<Option<i64>, Error> {
        self.conn
            .query_row(
                "SELECT value FROM sample
                  WHERE device_id = ?1 AND kind = ?2 AND measured_at BETWEEN ?3 - ?4 AND ?3 + ?4
                  ORDER BY abs(measured_at - ?3)
                  LIMIT 1",
                params![device_id, kind.id(), at.0, within.as_millis()],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn samples_from(
        &self,
        device_id: DeviceId,
        kind: SampleKind,
        source: Source,
        from: UnixMillis,
        to: UnixMillis,
    ) -> Result<Vec<SamplePoint>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT measured_at, value FROM sample
              WHERE device_id = ?1 AND kind = ?2 AND source = ?5
                AND measured_at BETWEEN ?3 AND ?4
              ORDER BY measured_at",
        )?;
        let rows = stmt.query_map(
            params![device_id, kind.id(), from.0, to.0, source.id()],
            SamplePoint::of,
        )?;
        rows.collect()
    }

    pub fn workouts(&self, device_id: DeviceId, limit: u32) -> Result<Vec<WorkoutRow>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started_at, ended_at, subcategory FROM workout
              WHERE device_id = ?1 ORDER BY started_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![device_id, limit], workout_row)?;
        rows.collect()
    }

    /// Every workout the span touches, including one still running, so what a
    /// stretch of the counter is missing can be worked out from its sessions.
    pub fn workouts_between(
        &self,
        device_id: DeviceId,
        from: UnixTime,
        to: UnixTime,
    ) -> Result<Vec<WorkoutRow>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started_at, ended_at, subcategory FROM workout
              WHERE device_id = ?1 AND started_at <= ?3
                AND coalesce(ended_at, ?3) >= ?2
              ORDER BY started_at",
        )?;
        let rows = stmt.query_map(params![device_id, from.0, to.0], workout_row)?;
        rows.collect()
    }

    pub fn first_workout(&self, device_id: DeviceId) -> Result<Option<UnixTime>, Error> {
        self.conn.query_row(
            "SELECT min(started_at) FROM workout WHERE device_id = ?1",
            params![device_id],
            |r| Ok(r.get::<_, Option<i64>>(0)?.map(UnixTime)),
        )
    }

    pub fn workout(&self, device_id: DeviceId, id: WorkoutId) -> Result<Option<WorkoutRow>, Error> {
        self.conn
            .query_row(
                "SELECT id, started_at, ended_at, subcategory FROM workout
                  WHERE device_id = ?1 AND id = ?2",
                params![device_id, id],
                workout_row,
            )
            .optional()
    }

    /// Windowed like [`Store::activity_minutes`].
    pub fn has_staging(&self, device_id: DeviceId, from: UnixTime, to: UnixTime) -> Result<bool, Error> {
        self.conn.query_row(
            concat!(
                "SELECT EXISTS (SELECT 1 FROM activity_minute WHERE device_id = ?1 AND ",
                window_overlaps!(),
                " AND sleep_level IS NOT NULL)"
            ),
            params![device_id, from.0, to.0, LONGEST_WINDOW_SECS],
            |r| r.get(0),
        )
    }

    /// Windowed like [`Store::activity_minutes`], and holding every minute the
    /// watch staged, awake ones included: which of them count as asleep is the
    /// caller's to decide.
    pub fn sleep_minutes(
        &self,
        device_id: DeviceId,
        from: UnixTime,
        to: UnixTime,
    ) -> Result<Vec<StageWindow>, Error> {
        let mut stmt = self.conn.prepare(
            concat!(
                "SELECT started_at, duration_secs, sleep_level FROM activity_minute WHERE device_id = ?1 AND ",
                window_overlaps!(),
                " AND sleep_level IS NOT NULL ORDER BY started_at"
            ),
        )?;
        let rows = stmt.query_map(
            params![device_id, from.0, to.0, LONGEST_WINDOW_SECS],
            |r| {
                Ok(StageWindow {
                    at: seconds(r, 0)?,
                    duration: window_length(r, 1)?,
                    level: r.get(2)?,
                })
            },
        )?;
        rows.collect()
    }

    pub fn activity_minutes(
        &self,
        device_id: DeviceId,
        from: UnixTime,
        to: UnixTime,
    ) -> Result<Vec<Minute>, Error> {
        let mut stmt = self.conn.prepare(
            concat!(
                "SELECT started_at, duration_secs, steps, distance, ascent, descent,
                        calories, met, walk_level, run_level, reco_v1, reco_v2, sleep_level
                   FROM activity_minute WHERE device_id = ?1 AND ",
                window_overlaps!(),
                " ORDER BY started_at"
            ),
        )?;
        let rows = stmt.query_map(
            params![device_id, from.0, to.0, LONGEST_WINDOW_SECS],
            |r| {
                Ok(Minute {
                    at: UnixTime(r.get(0)?),
                    duration: window_length(r, 1)?,
                    steps: r.get(2)?,
                    distance: r.get::<_, Option<i64>>(3)?.map(Hundredths::new),
                    ascent: r.get::<_, Option<i64>>(4)?.map(Hundredths::new),
                    descent: r.get::<_, Option<i64>>(5)?.map(Hundredths::new),
                    calories: r.get::<_, Option<i64>>(6)?.map(Hundredths::new),
                    met: r.get::<_, Option<i64>>(7)?.map(Hundredths::new),
                    walk_level: r.get(8)?,
                    run_level: r.get(9)?,
                    reco_v1: r.get(10)?,
                    reco_v2: r.get(11)?,
                    sleep_level: r.get(12)?,
                })
            },
        )?;
        rows.collect()
    }

    pub fn active_workout(&self, device_id: DeviceId) -> Result<Option<ActiveWorkout>, Error> {
        self.conn
            .query_row(
                "SELECT id, started_at, subcategory FROM workout
                  WHERE device_id = ?1 AND ended_at IS NULL
                  ORDER BY started_at DESC LIMIT 1",
                params![device_id],
                |r| {
                    Ok(ActiveWorkout {
                        id: r.get(0)?,
                        started_at: UnixTime(r.get(1)?),
                        subcategory: r.get(2)?,
                    })
                },
            )
            .optional()
    }

    /// A session still running owns everything recorded since it started, as
    /// the views that read it do.
    pub fn delete_workout(&self, device_id: DeviceId, id: WorkoutId) -> Result<(), Error> {
        let tx = self.conn.unchecked_transaction()?;
        let span: Option<(i64, Option<i64>)> = tx
            .query_row(
                "SELECT started_at * 1000, ended_at * 1000 FROM workout
                  WHERE device_id = ?1 AND id = ?2",
                params![device_id, id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((from, to)) = span {
            for table in ["marker", "track_point"] {
                tx.execute(
                    &format!(
                        "DELETE FROM {table}
                          WHERE device_id = ?1 AND at_ms >= ?2 AND (?3 IS NULL OR at_ms <= ?3)"
                    ),
                    params![device_id, from, to],
                )?;
            }
        }
        tx.execute(
            "DELETE FROM workout WHERE device_id = ?1 AND id = ?2",
            params![device_id, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// An end only ever moves earlier: extending one would claim time the watch
    /// never recorded as a session. Sets timed in the stretch cut off go with
    /// it, having nothing left to belong to.
    pub fn trim_workout(
        &self,
        device_id: DeviceId,
        id: WorkoutId,
        ended_at: UnixTime,
    ) -> Result<Trim, Error> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(WorkoutRow {
            started_at,
            ended_at: Some(was),
            ..
        }) = tx
            .query_row(
                "SELECT id, started_at, ended_at, subcategory FROM workout
                  WHERE device_id = ?1 AND id = ?2",
                params![device_id, id],
                workout_row,
            )
            .optional()?
        else {
            return Ok(Trim::OutsideSession);
        };
        if ended_at <= started_at || ended_at >= was {
            return Ok(Trim::OutsideSession);
        }
        tx.execute(
            "UPDATE workout SET ended_at = ?3 WHERE device_id = ?1 AND id = ?2",
            params![device_id, id, ended_at.0],
        )?;
        tx.execute(
            "DELETE FROM marker
              WHERE device_id = ?1 AND at_ms > ?2 AND at_ms <= ?3",
            params![device_id, ended_at.to_millis().0, was.to_millis().0],
        )?;
        tx.execute(
            "DELETE FROM track_point
              WHERE device_id = ?1 AND at_ms > ?2 AND at_ms <= ?3",
            params![device_id, ended_at.to_millis().0, was.to_millis().0],
        )?;
        tx.commit()?;
        Ok(Trim::Applied)
    }

    pub fn add_note(&self, at: UnixMillis, text: &str) -> Result<i64, Error> {
        self.conn.execute(
            "INSERT INTO note (at_ms, text) VALUES (?1, ?2)",
            params![at.0, text],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn notes(&self) -> Result<Vec<NoteRow>, Error> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, at_ms, text FROM note ORDER BY at_ms")?;
        let rows = stmt.query_map([], |r| {
            Ok(NoteRow {
                id: r.get(0)?,
                at: millis(r, 1)?,
                text: r.get(2)?,
            })
        })?;
        rows.collect()
    }

    pub fn delete_note(&self, id: i64) -> Result<(), Error> {
        self.conn
            .execute("DELETE FROM note WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn notification_rules(&self) -> Result<Vec<StoredRule>, Error> {
        let mut senders: HashMap<RuleId, Vec<SenderName>> = HashMap::new();
        let mut stmt = self
            .conn
            .prepare("SELECT rule_id, name FROM notification_rule_sender ORDER BY rule_id, name")?;
        let rows = stmt.query_map([], |r| {
            let id: RuleId = r.get(0)?;
            let name: String = r.get(1)?;
            let name = SenderName::parse(&name).map_err(|e| corrupt(1, e))?;
            Ok((id, name))
        })?;
        for row in rows {
            let (id, name) = row?;
            senders.entry(id).or_default().push(name);
        }

        let mut stmt = self.conn.prepare(
            "SELECT id, app, days, start_minute, end_minute FROM notification_rule ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            let id: RuleId = r.get(0)?;
            let app: String = r.get(1)?;
            let app = AppId::parse(&app).map_err(|e| corrupt(1, e))?;
            Ok((id, app, rule_schedule(r)?))
        })?;
        rows.map(|row| {
            let (id, app, schedule) = row?;
            let senders = match senders.remove(&id) {
                None => Senders::Anyone,
                Some(names) => Senders::Only(names),
            };
            Ok(StoredRule {
                id,
                rule: Rule { app, senders, schedule },
            })
        })
        .collect()
    }

    pub fn add_notification_rule(&mut self, rule: &Rule) -> Result<RuleId, Error> {
        let (days, start, end) = schedule_columns(rule.schedule);
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO notification_rule (app, days, start_minute, end_minute)
             VALUES (?1, ?2, ?3, ?4)",
            params![rule.app.as_str(), days, start, end],
        )?;
        let id = RuleId(tx.last_insert_rowid());
        insert_senders(&tx, id, &rule.senders)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn replace_notification_rule(&mut self, id: RuleId, rule: &Rule) -> Result<(), Error> {
        let (days, start, end) = schedule_columns(rule.schedule);
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE notification_rule
                SET app = ?2, days = ?3, start_minute = ?4, end_minute = ?5
              WHERE id = ?1",
            params![id, rule.app.as_str(), days, start, end],
        )?;
        if changed == 0 {
            return Err(Error::QueryReturnedNoRows);
        }
        tx.execute(
            "DELETE FROM notification_rule_sender WHERE rule_id = ?1",
            params![id],
        )?;
        insert_senders(&tx, id, &rule.senders)?;
        tx.commit()
    }

    pub fn delete_notification_rule(&self, id: RuleId) -> Result<(), Error> {
        self.conn
            .execute("DELETE FROM notification_rule WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn mark_set(
        &self,
        device_id: DeviceId,
        at: UnixMillis,
        boundary: SetBoundary,
    ) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO marker (device_id, at_ms, edge) VALUES (?1, ?2, ?3)
             ON CONFLICT DO NOTHING",
            params![device_id, at.0, boundary.id()],
        )?;
        Ok(())
    }

    pub fn markers(
        &self,
        device_id: DeviceId,
        from: UnixMillis,
        to: UnixMillis,
    ) -> Result<Vec<MarkerRow>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT at_ms, edge FROM marker
              WHERE device_id = ?1 AND at_ms BETWEEN ?2 AND ?3 ORDER BY at_ms",
        )?;
        let rows = stmt.query_map(params![device_id, from.0, to.0], |r| {
            let edge: i64 = r.get(1)?;
            Ok(MarkerRow {
                at: millis(r, 0)?,
                boundary: match edge {
                    0 => SetBoundary::Start,
                    1 => SetBoundary::End,
                    other => return Err(corrupt(1, format!("set edge {other}"))),
                },
            })
        })?;
        rows.collect()
    }

    pub fn record_fixes(&mut self, device_id: DeviceId, fixes: &[Fix]) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO track_point (device_id, at_ms, lat_e7, lon_e7,
                     altitude_cm, accuracy_cm, speed_mm_s, bearing_cdeg)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT DO NOTHING",
            )?;
            for fix in fixes {
                stmt.execute(params![
                    device_id,
                    fix.at.0,
                    fix.lat_e7,
                    fix.lon_e7,
                    fix.altitude_cm,
                    fix.accuracy_cm,
                    fix.speed_mm_s,
                    fix.bearing_cdeg,
                ])?;
            }
        }
        tx.commit()
    }

    pub fn track_points(
        &self,
        device_id: DeviceId,
        from: UnixMillis,
        to: UnixMillis,
    ) -> Result<Vec<Fix>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT at_ms, lat_e7, lon_e7, altitude_cm, accuracy_cm, speed_mm_s, bearing_cdeg
               FROM track_point
              WHERE device_id = ?1 AND at_ms BETWEEN ?2 AND ?3
              ORDER BY at_ms",
        )?;
        let rows = stmt.query_map(params![device_id, from.0, to.0], |r| {
            Ok(Fix {
                at: UnixMillis(r.get(0)?),
                lat_e7: r.get(1)?,
                lon_e7: r.get(2)?,
                altitude_cm: r.get(3)?,
                accuracy_cm: r.get(4)?,
                speed_mm_s: r.get(5)?,
                bearing_cdeg: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    pub fn charge_periods(
        &self,
        device_id: DeviceId,
        from: UnixMillis,
        to: UnixMillis,
    ) -> Result<Vec<ChargePeriod>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT measured_at, value FROM sample
              WHERE device_id = ?1 AND kind = ?2
                AND measured_at <= ?4
                AND measured_at >= COALESCE(
                    (SELECT max(measured_at) FROM sample
                      WHERE device_id = ?1 AND kind = ?2 AND measured_at < ?3), ?3)
              ORDER BY measured_at",
        )?;
        let rows = stmt.query_map(
            params![device_id, SampleKind::BatteryState.id(), from.0, to.0],
            SamplePoint::of,
        )?;

        let mut periods = Vec::new();
        let mut open: Option<UnixMillis> = None;
        for row in rows {
            let point = row?;
            match (open, point.value == BATTERY_STATE_CHARGING) {
                (None, true) => open = Some(point.at.max(from)),
                (Some(start), false) => {
                    periods.push(ChargePeriod {
                        from: start,
                        to: Some(point.at),
                    });
                    open = None;
                }
                _ => {}
            }
        }
        if let Some(start) = open {
            periods.push(ChargePeriod {
                from: start,
                to: None,
            });
        }
        Ok(periods)
    }

    /// Delta-coded recordings stay on file but are not offered: nothing here
    /// decodes them, and read as plain samples they are a wrong waveform. Nor
    /// are signal types that are not ECG leads. Both are named in the listing.
    pub fn ecgs(&self, device_id: DeviceId) -> Result<EcgListing, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT id, measured_at, signal_type, sampling_hz, length(samples), format
               FROM ecg
              WHERE device_id = ?1
              ORDER BY measured_at DESC",
        )?;
        let rows = stmt.query_map(params![device_id], |r| {
            let id: EcgId = r.get(0)?;
            let unreadable = |fault| Ok(Err(UnreadableEcg { id, fault }));
            let format: u8 = r.get(5)?;
            if format == SampleFormat::DELTA_META {
                return unreadable(EcgFault::DeltaCoded);
            }
            let signal_type: u16 = r.get(2)?;
            let Some(kind) = SignalKind::from_type_id(signal_type) else {
                return unreadable(EcgFault::NotAnEcgSignal(signal_type));
            };
            let hz: i64 = r.get(3)?;
            let Some(sampling_hz) = u16::try_from(hz).ok().and_then(SamplingHz::new) else {
                return unreadable(EcgFault::SamplingRate(hz));
            };
            Ok(Ok(EcgSummaryRow {
                id,
                measured_at: millis(r, 1)?,
                kind,
                sampling_hz,
                sample_bytes: r.get(4)?,
            }))
        })?;
        let parsed: Vec<Result<EcgSummaryRow, UnreadableEcg>> = rows.collect::<Result<_, Error>>()?;
        let (rows, unreadable): (Vec<_>, Vec<_>) = parsed.into_iter().partition(Result::is_ok);
        Ok(EcgListing {
            rows: rows.into_iter().map(Result::unwrap).collect(),
            unreadable: unreadable.into_iter().map(Result::unwrap_err).collect(),
        })
    }

    pub fn ecg_measures(&self, ecg_id: EcgId) -> Result<Vec<EcgMeasure>, Error> {
        let mut stmt = self
            .conn
            .prepare("SELECT type, value, exponent FROM ecg_measure WHERE ecg_id = ?1")?;
        let rows = stmt.query_map(params![ecg_id], |r| {
            Ok(EcgMeasure {
                kind: MeasureType(r.get(0)?),
                value: r.get(1)?,
                exponent: r.get(2)?,
            })
        })?;
        rows.collect()
    }

    /// None for an id not on file and for a delta-coded recording, which
    /// [`Store::ecgs`] does not offer either. Any other row that cannot be
    /// taken apart is an error.
    pub fn ecg(&self, id: EcgId) -> Result<Option<StoredEcg>, Error> {
        self.conn
            .query_row(
                "SELECT measured_at, signal_type, format, sampling_hz, lead_count, samples
                   FROM ecg WHERE id = ?1 AND format != ?2",
                params![id, SampleFormat::DELTA_META],
                |r| {
                    let samples: Vec<u8> = r.get(5)?;
                    let recording = Recording::decode(
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        &samples,
                    )
                    .map_err(|err| corrupt(5, err))?;
                    Ok(StoredEcg {
                        measured_at: millis(r, 0)?,
                        recording,
                    })
                },
            )
            .optional()
    }

    /// Newest first, each with the PPG verdict code when the watch sent one.
    pub fn afib_episodes(&self, device_id: DeviceId) -> Result<Vec<AfibEpisodeRow>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT e.id, e.measured_at, e.duration_secs, m.value, e.attrib
               FROM afib_episode e
               LEFT JOIN afib_episode_measure m
                 ON m.parent_id = e.id AND m.type = ?2
              WHERE e.device_id = ?1
              ORDER BY e.measured_at DESC",
        )?;
        let rows = stmt.query_map(params![device_id, MeasureType::PPG_AFIB_RESULT.0], |r| {
            Ok(AfibEpisodeRow {
                id: r.get(0)?,
                measured_at: millis(r, 1)?,
                duration: Duration::from_secs(r.get(2)?),
                verdict: r.get(3)?,
                attrib: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Every reading from `from` up to and including the one `id` names,
    /// oldest first, with its beat intervals as stored; empty if `id` is not
    /// a reading of this device.
    pub fn afib_readings_up_to(
        &self,
        device_id: DeviceId,
        id: i64,
        from: UnixMillis,
    ) -> Result<Vec<AfibReadingRow>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT e.id, e.measured_at, e.duration_secs, e.sampling_hz, e.sample_bytes,
                    e.samples, e.attrib
               FROM afib_episode e
              WHERE e.device_id = ?1
                AND e.measured_at >= ?3
                AND e.measured_at <= (SELECT measured_at FROM afib_episode
                                       WHERE id = ?2 AND device_id = ?1)
              ORDER BY e.measured_at",
        )?;
        let rows = stmt.query_map(params![device_id, id, from.0], |r| {
            Ok(AfibReadingRow {
                id: r.get(0)?,
                measured_at: millis(r, 1)?,
                duration: Duration::from_secs(r.get(2)?),
                sampling_hz: r.get(3)?,
                sample_bytes: r.get(4)?,
                samples: r.get(5)?,
                attrib: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    pub fn count(&self, table: &str) -> Result<i64, Error> {
        self.conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

fn workout_row(r: &rusqlite::Row<'_>) -> Result<WorkoutRow, Error> {
    Ok(WorkoutRow {
        id: r.get(0)?,
        started_at: seconds(r, 1)?,
        ended_at: r.get::<_, Option<i64>>(2)?.map(UnixTime),
        subcategory: r.get(3)?,
    })
}

fn thin_levels(mut newest: HashMap<i64, (i64, i64)>, records: &[Record]) -> Vec<&Record> {
    let mut kept = Vec::with_capacity(records.len());
    for record in records {
        let Record::Sample {
            measured_at,
            kind,
            value,
            source: Source::Live,
            ..
        } = record
        else {
            kept.push(record);
            continue;
        };
        if !kind.is_level() {
            kept.push(record);
            continue;
        }
        if let Some((last_at, last_value)) = newest.get(&kind.id()) {
            if value == last_value && *measured_at - UnixMillis(*last_at) < LEVEL_MAX_GAP {
                continue;
            }
        }
        newest.insert(kind.id(), (measured_at.0, *value));
        kept.push(record);
    }
    kept
}

/// The tables a measurement the watch kept between syncs is written to: the
/// record, and one row per measure it came with.
#[derive(Clone, Copy)]
enum KeptTable {
    AfibEpisode,
    Spo2Check,
}

impl KeptTable {
    fn names(self) -> (&'static str, &'static str) {
        match self {
            KeptTable::AfibEpisode => ("afib_episode", "afib_episode_measure"),
            KeptTable::Spo2Check => ("spo2_check", "spo2_check_measure"),
        }
    }
}

fn store_kept(
    tx: &rusqlite::Transaction<'_>,
    table: KeptTable,
    device_id: DeviceId,
    measured_at: UnixTime,
    signal: &Signal,
) -> Result<(), Error> {
    let (records, measures) = table.names();
    let measured_at = measured_at.to_millis().0;
    let (offset, gain, qfix) = match &signal.units {
        Some(u) => (Some(u.offset), Some(u.gain), Some(u.qfix)),
        None => (None, None, None),
    };
    tx.execute(
        &format!(
            "INSERT INTO {records} (device_id, measured_at, duration_secs, sampling_hz,
                                    sample_bytes, resolution_bits, unit_offset, gain, qfix,
                                    samples, attrib)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT DO NOTHING"
        ),
        params![
            device_id,
            measured_at,
            signal.extend.duration,
            signal.meta.sampling_freq,
            signal.meta.size,
            signal.meta.resolution,
            offset,
            gain,
            qfix,
            signal.data,
            signal.measure.as_ref().map(|m| m.attrib),
        ],
    )?;
    let parent_id: i64 = tx.query_row(
        &format!("SELECT id FROM {records} WHERE device_id = ?1 AND measured_at = ?2"),
        params![device_id, measured_at],
        |r| r.get(0),
    )?;
    for measure in &signal.measures {
        tx.execute(
            &format!(
                "INSERT INTO {measures} (parent_id, type, value, exponent)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT DO NOTHING"
            ),
            params![parent_id, measure.r#type, measure.value, measure.exponent],
        )?;
    }
    Ok(())
}

fn store_ecg(
    tx: &rusqlite::Transaction<'_>,
    device_id: DeviceId,
    measured_at: UnixTime,
    signal: &Signal,
) -> Result<(), Error> {
    let measured_at = measured_at.to_millis().0;
    let (offset, gain, qfix) = match &signal.units {
        Some(u) => (Some(u.offset), Some(u.gain), Some(u.qfix)),
        None => (None, None, None),
    };
    tx.execute(
        "INSERT INTO ecg (device_id, measured_at, signal_type, sampling_hz, lead_count,
                          resolution_bits, format, unit_offset, gain, qfix,
                          declared_bytes, samples)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT DO NOTHING",
        params![
            device_id,
            measured_at,
            signal.meta.r#type,
            signal.meta.sampling_freq,
            signal.meta.channel,
            signal.meta.resolution,
            signal.meta.format,
            offset,
            gain,
            qfix,
            signal.declared_size() as i64,
            signal.data,
        ],
    )?;

    let ecg_id: i64 = tx.query_row(
        "SELECT id FROM ecg WHERE device_id = ?1 AND measured_at = ?2 AND signal_type = ?3",
        params![device_id, measured_at, signal.meta.r#type],
        |r| r.get(0),
    )?;
    for measure in &signal.measures {
        tx.execute(
            "INSERT INTO ecg_measure (ecg_id, type, value, exponent)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT DO NOTHING",
            params![ecg_id, measure.r#type, measure.value, measure.exponent],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(ms: &[i64]) -> Edges {
        Edges::new(ms.iter().copied().map(UnixMillis).collect()).unwrap()
    }
    use wpp::client::{SampleKind, Source};
    use wpp::units::UnixMillis;

    fn sample(at: i64, value: i64, source: Source) -> Record {
        Record::Sample {
            measured_at: UnixMillis(at),
            kind: SampleKind::HeartRate,
            value,
            quality: Some(4),
            source,
            window_secs: Some(60),
            context: None,
        }
    }

    fn at(at_ms: i64) -> Fix {
        Fix {
            at: UnixMillis(at_ms),
            lat_e7: 523_791_000,
            lon_e7: 49_003_000,
            altitude_cm: Some(150),
            accuracy_cm: Some(480),
            speed_mm_s: Some(3_200),
            bearing_cdeg: None,
        }
    }

    fn permanent(id: u16) -> Feature {
        Feature {
            id: FeatureId(id),
            schedule: FeatureSchedule::Permanent,
        }
    }

    #[test]
    fn a_scheduled_feature_keeps_its_window_across_the_round_trip() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let armed = Feature {
            id: FeatureId(9),
            schedule: FeatureSchedule::Window {
                start: UnixTime(100),
                end: UnixTime(86_500),
            },
        };
        store.set_features(device, &[permanent(20), armed]).unwrap();
        assert_eq!(store.features(device).unwrap(), vec![armed, permanent(20)]);
    }

    #[test]
    fn the_defaults_are_seeded_once_and_an_emptied_set_stays_empty() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let defaults = vec![permanent(20), permanent(27)];

        assert_eq!(store.features_or_seed(device, &defaults).unwrap(), defaults);

        store.set_features(device, &[]).unwrap();
        assert!(store
            .features_or_seed(device, &defaults)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn an_activity_window_survives_the_round_trip_and_re_storing_it() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let minute = Minute {
            duration: wpp::units::Duration::from_secs(60),
            steps: Some(94),
            distance: Some(wpp::units::Hundredths::new(7180)),
            calories: Some(wpp::units::Hundredths::new(245)),
            met: Some(wpp::units::Hundredths::new(290)),
            walk_level: Some(2),
            ..Minute::opened(UnixTime(5000))
        };
        let batch = vec![
            Record::Activity(minute),
            Record::Activity(Minute {
                duration: wpp::units::Duration::from_secs(960),
                ..Minute::opened(UnixTime(5060))
            }),
        ];
        store.store(device, &batch).unwrap();
        store.store(device, &batch).unwrap();
        let read = store.activity_minutes(device, UnixTime(0), UnixTime(10_000)).unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!(read[0], minute);
    }

    #[test]
    fn a_window_straddling_the_start_of_the_span_is_read() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[Record::Activity(Minute {
                    duration: wpp::units::Duration::from_secs(900),
                    steps: Some(30),
                    ..Minute::opened(UnixTime(1000))
                })],
            )
            .unwrap();
        assert_eq!(store.activity_minutes(device, UnixTime(1500), UnixTime(5000)).unwrap().len(), 1);
        assert_eq!(store.activity_minutes(device, UnixTime(2000), UnixTime(5000)).unwrap().len(), 0);
    }

    #[test]
    fn each_window_reports_its_own_peak() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[
                    sample(1000, 62, Source::Stored),
                    sample(1500, 88, Source::Stored),
                    sample(2500, 71, Source::Stored),
                    sample(4000, 90, Source::Stored),
                ],
            )
            .unwrap();
        let kind = SampleKind::HeartRate;
        let found = store
            .windowed_max(device, kind, &edges(&[1000, 2000, 3000, 4000]))
            .unwrap();
        assert_eq!(found, vec![Some(88), Some(71), None]);
    }

    fn telegram_rule(senders: Senders, schedule: Schedule) -> Rule {
        Rule {
            app: AppId::parse("org.telegram.messenger").unwrap(),
            senders,
            schedule,
        }
    }

    #[test]
    fn notification_rules_round_trip_every_schedule_and_sender_shape() {
        use wpp::notification_rules::Weekday;
        let mut store = Store::open_in_memory().unwrap();
        let weekdays = Weekdays::of(&Weekday::ALL[..5]).unwrap();
        let window = DailyWindow::new(
            MinuteOfDay::new(16 * 60).unwrap(),
            MinuteOfDay::new(19 * 60).unwrap(),
        )
        .unwrap();
        let rules = [
            telegram_rule(
                Senders::only(vec![SenderName::parse("Alice").unwrap()]).unwrap(),
                Schedule::Weekly { days: weekdays, hours: Hours::Between(window) },
            ),
            telegram_rule(Senders::Anyone, Schedule::Always),
            telegram_rule(
                Senders::only(vec![
                    SenderName::parse("Alice").unwrap(),
                    SenderName::parse("Bob").unwrap(),
                ])
                .unwrap(),
                Schedule::Weekly { days: weekdays, hours: Hours::AllDay },
            ),
        ];
        let ids: Vec<RuleId> = rules
            .iter()
            .map(|rule| store.add_notification_rule(rule).unwrap())
            .collect();
        let stored = store.notification_rules().unwrap();
        assert_eq!(stored.iter().map(|s| s.id).collect::<Vec<_>>(), ids);
        assert_eq!(stored.iter().map(|s| s.rule.clone()).collect::<Vec<_>>(), rules);
    }

    #[test]
    fn replacing_a_rule_swaps_its_senders_and_deleting_takes_them_too() {
        let mut store = Store::open_in_memory().unwrap();
        let id = store
            .add_notification_rule(&telegram_rule(
                Senders::only(vec![SenderName::parse("Alice").unwrap()]).unwrap(),
                Schedule::Always,
            ))
            .unwrap();
        let replacement = telegram_rule(
            Senders::only(vec![SenderName::parse("Bob").unwrap()]).unwrap(),
            Schedule::Always,
        );
        store.replace_notification_rule(id, &replacement).unwrap();
        assert_eq!(store.notification_rules().unwrap()[0].rule, replacement);

        store.delete_notification_rule(id).unwrap();
        assert!(store.notification_rules().unwrap().is_empty());
        assert_eq!(store.count("notification_rule_sender").unwrap(), 0);
        assert!(matches!(
            store.replace_notification_rule(id, &replacement),
            Err(Error::QueryReturnedNoRows)
        ));
    }

    #[test]
    fn notes_come_back_in_time_order_and_go_when_deleted() {
        let store = Store::open_in_memory().unwrap();
        let later = store.add_note(UnixMillis(2000), "30 mg").unwrap();
        let earlier = store.add_note(UnixMillis(1000), "20 mg").unwrap();
        assert_eq!(
            store.notes().unwrap(),
            vec![
                NoteRow { id: earlier, at: UnixMillis(1000), text: "20 mg".to_string() },
                NoteRow { id: later, at: UnixMillis(2000), text: "30 mg".to_string() },
            ]
        );
        store.delete_note(earlier).unwrap();
        assert_eq!(store.notes().unwrap().len(), 1);
        assert!(
            store.add_note(UnixMillis(3000), "").is_err(),
            "an empty note says nothing"
        );
    }

    #[test]
    fn hours_worn_fall_in_the_window_their_samples_do_when_edges_miss_the_hour() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        const HOUR: i64 = 3_600_000;
        let half_past = HOUR / 2;
        let records = vec![
            sample(half_past + 600_000, 60, Source::Stored),
            sample(2 * HOUR + 60_000, 60, Source::Stored),
            sample(2 * HOUR + half_past + 60_000, 60, Source::Stored),
        ];
        store.store(device, &records).unwrap();
        let found = store
            .windowed_hours(
                device,
                SampleKind::HeartRate,
                &edges(&[0, half_past, 2 * HOUR + half_past, 4 * HOUR]),
            )
            .unwrap();
        assert_eq!(found, vec![0, 2, 1]);
    }

    #[test]
    fn hours_worn_count_once_however_dense_the_readings() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        const HOUR: i64 = 3_600_000;
        let mut records: Vec<Record> = (0..3600)
            .map(|second| sample(HOUR + second * 1000, 120, Source::Live))
            .collect();
        records.push(sample(3 * HOUR + 600_000, 60, Source::Stored));
        records.push(sample(5 * HOUR, 60, Source::Stored));
        store.store(device, &records).unwrap();
        let kind = SampleKind::HeartRate;
        let found = store
            .windowed_hours(device, kind, &edges(&[0, 4 * HOUR, 8 * HOUR]))
            .unwrap();
        assert_eq!(found, vec![2, 1]);
    }

    #[test]
    fn re_storing_the_same_window_does_not_duplicate() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let batch = vec![
            sample(1000, 62, Source::Stored),
            sample(1060, 65, Source::Stored),
        ];
        store.store(device, &batch).unwrap();
        store.store(device, &batch).unwrap();
        assert_eq!(store.count("sample").unwrap(), 2);
    }

    #[test]
    fn an_afib_episode_is_listed_with_its_verdict_and_kept_once() {
        use wpp::objects::{
            StoredMeasureData, StoredMeasureMeta, StoredSignalMeta, StoredSignalMetaExtend,
        };
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let episode = Record::PpgAfib {
            measured_at: UnixTime(1785509120),
            signal: Box::new(Signal {
                meta: StoredSignalMeta {
                    r#type: 5,
                    sampling_freq: 100,
                    format: 0,
                    size: 1,
                    resolution: 8,
                    channel: 1,
                },
                extend: StoredSignalMetaExtend {
                    duration: 29,
                    total_size: 4,
                    filter_bank: 0,
                },
                units: None,
                measure: Some(StoredMeasureMeta {
                    uid: 1785509120,
                    user_id_cnt: 1,
                    user_id: vec![44128913],
                    attrib: 0,
                    time: 1785509120,
                }),
                measures: vec![StoredMeasureData {
                    value: 1,
                    r#type: 139,
                    exponent: 0,
                }],
                data: vec![85, 74, 67, 63],
            }),
        };
        store.store(device, &[episode.clone()]).unwrap();
        store.store(device, &[episode]).unwrap();
        assert_eq!(
            store.afib_episodes(device).unwrap(),
            vec![AfibEpisodeRow {
                id: 1,
                measured_at: UnixMillis(1_785_509_120_000),
                duration: Duration::from_secs(29),
                verdict: Some(1),
                attrib: Some(0),
            }]
        );
    }

    #[test]
    fn readings_up_to_one_come_oldest_first_and_stop_at_it() {
        use wpp::objects::{StoredMeasureMeta, StoredSignalMeta, StoredSignalMetaExtend};
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let reading = |at: u32, attrib: u8| Record::PpgAfib {
            measured_at: UnixTime(at as i64),
            signal: Box::new(Signal {
                meta: StoredSignalMeta {
                    r#type: 5,
                    sampling_freq: 100,
                    format: 0,
                    size: 1,
                    resolution: 8,
                    channel: 1,
                },
                extend: StoredSignalMetaExtend {
                    duration: 29,
                    total_size: 2,
                    filter_bank: 0,
                },
                units: None,
                measure: Some(StoredMeasureMeta {
                    uid: at,
                    user_id_cnt: 1,
                    user_id: vec![44128913],
                    attrib,
                    time: at,
                }),
                measures: Vec::new(),
                data: vec![85, 110],
            }),
        };
        store
            .store(
                device,
                &[reading(3000, 0), reading(1000, 0), reading(2000, 7)],
            )
            .unwrap();
        let confirmed = store
            .afib_episodes(device)
            .unwrap()
            .into_iter()
            .find(|row| row.attrib == Some(7))
            .unwrap();
        let rows = store
            .afib_readings_up_to(device, confirmed.id, UnixMillis(1_500_000))
            .unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| (r.measured_at.0, r.attrib))
                .collect::<Vec<_>>(),
            vec![(2_000_000, Some(7))]
        );
        let rows = store.afib_readings_up_to(device, confirmed.id, UnixMillis(0)).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].samples, vec![85, 110]);
    }

    #[test]
    fn a_spo2_check_keeps_its_units_and_measures() {
        use wpp::objects::{
            StoredMeasureData, StoredMeasureMeta, StoredSignalMeta, StoredSignalMetaExtend,
            UnitConversionParameters,
        };
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let check = Record::Spo2Check {
            measured_at: UnixTime(1786729849),
            signal: Box::new(Signal {
                meta: StoredSignalMeta {
                    r#type: 4,
                    sampling_freq: 25,
                    format: 0,
                    size: 4,
                    resolution: 19,
                    channel: 1,
                },
                extend: StoredSignalMetaExtend {
                    duration: 1,
                    total_size: 1,
                    filter_bank: 0,
                },
                units: Some(UnitConversionParameters {
                    offset: 3,
                    gain: 5,
                    qfix: 7,
                }),
                measure: Some(StoredMeasureMeta {
                    uid: 0,
                    user_id_cnt: 1,
                    user_id: vec![44128913],
                    attrib: 0,
                    time: 1786729849,
                }),
                measures: vec![
                    StoredMeasureData {
                        value: 0,
                        r#type: 54,
                        exponent: -1,
                    },
                    StoredMeasureData {
                        value: -1,
                        r#type: 89,
                        exponent: 0,
                    },
                ],
                data: vec![0],
            }),
        };
        store.store(device, &[check.clone()]).unwrap();
        store.store(device, &[check]).unwrap();
        assert_eq!(store.count("spo2_check").unwrap(), 1);
        assert_eq!(store.count("spo2_check_measure").unwrap(), 2);
        let units: (i64, i64, i64) = store
            .connection()
            .query_row("SELECT unit_offset, gain, qfix FROM spo2_check", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(units, (3, 5, 7));
    }

    #[test]
    fn live_and_stored_samples_coexist() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[
                    sample(1000, 62, Source::Stored),
                    sample(1000, 63, Source::Live),
                ],
            )
            .unwrap();
        assert_eq!(store.count("sample").unwrap(), 2);
    }

    #[test]
    fn a_workout_stop_completes_the_row_its_start_created() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[Record::WorkoutStarted {
                    started_at: UnixTime(1784998983),
                    subcategory: 16,
                }],
            )
            .unwrap();
        store
            .store(
                device,
                &[Record::WorkoutEnded {
                    started_at: UnixTime(1784998983),
                    ended_at: UnixTime(1784999069),
                    paused_secs: 0,
                }],
            )
            .unwrap();
        let (ended, subcategory): (i64, i64) = store
            .connection()
            .query_row("SELECT ended_at, subcategory FROM workout", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(store.count("workout").unwrap(), 1);
        assert_eq!(ended, 1784999069);
        assert_eq!(subcategory, 16, "the stop must not clobber the category");
    }

    #[test]
    fn a_dropped_workout_takes_the_row_its_start_created_with_it() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[Record::WorkoutStarted {
                    started_at: UnixTime(1784998983),
                    subcategory: 16,
                }],
            )
            .unwrap();
        store
            .store(
                device,
                &[Record::WorkoutDropped {
                    started_at: UnixTime(1784998983),
                }],
            )
            .unwrap();
        assert_eq!(store.count("workout").unwrap(), 0);
    }

    #[test]
    fn deleting_a_workout_keeps_its_samples_and_drops_its_marks() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[
                    Record::WorkoutStarted {
                        started_at: UnixTime(1000),
                        subcategory: 16,
                    },
                    Record::WorkoutEnded {
                        started_at: UnixTime(1000),
                        ended_at: UnixTime(1100),
                        paused_secs: 0,
                    },
                    sample(1_050_000, 120, Source::Live),
                ],
            )
            .unwrap();
        store.mark_set(device, UnixMillis(1_020_000), SetBoundary::Start).unwrap();
        store.mark_set(device, UnixMillis(1_040_000), SetBoundary::End).unwrap();
        store.mark_set(device, UnixMillis(1_200_000), SetBoundary::Start).unwrap();

        let id = store.workouts(device, 10).unwrap()[0].id;
        store.delete_workout(device, id).unwrap();

        assert_eq!(store.count("workout").unwrap(), 0);
        assert_eq!(store.count("sample").unwrap(), 1);
        assert_eq!(store.count("marker").unwrap(), 1);
    }

    #[test]
    fn deleting_a_workout_takes_the_route_recorded_under_it() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[
                    Record::WorkoutStarted {
                        started_at: UnixTime(1000),
                        subcategory: 6,
                    },
                    Record::WorkoutEnded {
                        started_at: UnixTime(1000),
                        ended_at: UnixTime(1100),
                        paused_secs: 0,
                    },
                ],
            )
            .unwrap();
        store
            .record_fixes(device, &[at(1_020_000), at(1_090_000), at(1_200_000)])
            .unwrap();

        let id = store.workouts(device, 10).unwrap()[0].id;
        store.delete_workout(device, id).unwrap();

        assert_eq!(
            store.track_points(device, UnixMillis(0), UnixMillis(i64::MAX)).unwrap(),
            vec![at(1_200_000)],
            "only the fixes inside the session go with it"
        );
    }

    #[test]
    fn a_fix_survives_the_round_trip_with_every_field_it_arrived_with() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let bare = Fix {
            altitude_cm: None,
            accuracy_cm: None,
            speed_mm_s: None,
            bearing_cdeg: Some(18_000),
            ..at(2_000_000)
        };
        store.record_fixes(device, &[at(1_000_000), bare]).unwrap();

        assert_eq!(
            store.track_points(device, UnixMillis(0), UnixMillis(i64::MAX)).unwrap(),
            vec![at(1_000_000), bare]
        );
    }

    #[test]
    fn a_fix_already_recorded_is_not_recorded_twice() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store.record_fixes(device, &[at(1_000_000)]).unwrap();
        store.record_fixes(device, &[at(1_000_000)]).unwrap();

        assert_eq!(store.count("track_point").unwrap(), 1);
    }

    #[test]
    fn trimming_a_workout_pulls_its_end_back_and_drops_the_sets_after_it() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[
                    Record::WorkoutStarted {
                        started_at: UnixTime(1000),
                        subcategory: 16,
                    },
                    Record::WorkoutEnded {
                        started_at: UnixTime(1000),
                        ended_at: UnixTime(1300),
                        paused_secs: 0,
                    },
                ],
            )
            .unwrap();
        store.mark_set(device, UnixMillis(1_050_000), SetBoundary::Start).unwrap();
        store.mark_set(device, UnixMillis(1_060_000), SetBoundary::End).unwrap();
        store.mark_set(device, UnixMillis(1_250_000), SetBoundary::Start).unwrap();
        store
            .record_fixes(device, &[at(1_050_000), at(1_150_000), at(1_250_000)])
            .unwrap();

        let id = store.workouts(device, 10).unwrap()[0].id;
        let outcome = store.trim_workout(device, id, UnixTime(1100)).unwrap();

        assert_eq!(outcome, Trim::Applied);
        assert_eq!(
            store.workout(device, id).unwrap().unwrap().ended_at,
            Some(UnixTime(1100))
        );
        assert_eq!(store.count("marker").unwrap(), 2);
        assert_eq!(
            store.track_points(device, UnixMillis(0), UnixMillis(i64::MAX)).unwrap(),
            vec![at(1_050_000)],
            "the route past the new end goes with the sets"
        );
    }

    #[test]
    fn a_trim_outside_the_recorded_session_leaves_it_alone() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[
                    Record::WorkoutStarted {
                        started_at: UnixTime(1000),
                        subcategory: 16,
                    },
                    Record::WorkoutEnded {
                        started_at: UnixTime(1000),
                        ended_at: UnixTime(1300),
                        paused_secs: 0,
                    },
                ],
            )
            .unwrap();
        let id = store.workouts(device, 10).unwrap()[0].id;

        for asked in [
            UnixTime(1400),
            UnixTime(1300),
            UnixTime(900),
            UnixTime(1000),
        ] {
            assert_eq!(
                store.trim_workout(device, id, asked).unwrap(),
                Trim::OutsideSession,
                "{asked:?} is not inside the session"
            );
        }
        assert_eq!(
            store.workout(device, id).unwrap().unwrap().ended_at,
            Some(UnixTime(1300))
        );
    }

    #[test]
    fn a_running_workout_has_no_end_to_trim() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[Record::WorkoutStarted {
                    started_at: UnixTime(1000),
                    subcategory: 16,
                }],
            )
            .unwrap();
        let id = store.workouts(device, 10).unwrap()[0].id;

        assert_eq!(
            store.trim_workout(device, id, UnixTime(1100)).unwrap(),
            Trim::OutsideSession
        );
        assert!(store.active_workout(device).unwrap().is_some());
    }

    #[test]
    fn a_series_reaches_one_point_past_each_end_of_the_window() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[
                    sample(1_000, 60, Source::Stored),
                    sample(2_000, 61, Source::Stored),
                    sample(3_000, 62, Source::Stored),
                    sample(4_000, 63, Source::Stored),
                    sample(5_000, 64, Source::Stored),
                ],
            )
            .unwrap();

        let kind = SampleKind::HeartRate;
        let series = store.series(device, kind, UnixMillis(2_500), UnixMillis(3_500), 100).unwrap();
        let times: Vec<i64> = series.iter().map(|p| p.at.0).collect();
        assert_eq!(times, vec![2_000, 3_000, 4_000], "one either side of 3000");

        let head = store.series(device, kind, UnixMillis(0), UnixMillis(1_500), 100).unwrap();
        assert_eq!(
            head.iter().map(|p| p.at.0).collect::<Vec<_>>(),
            vec![1_000, 2_000]
        );
        let tail = store.series(device, kind, UnixMillis(4_500), UnixMillis(9_000), 100).unwrap();
        assert_eq!(
            tail.iter().map(|p| p.at.0).collect::<Vec<_>>(),
            vec![4_000, 5_000]
        );
    }

    #[test]
    fn charging_periods_come_out_of_the_state_series() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let state = |at: i64, v: i64| Record::Sample {
            measured_at: wpp::units::UnixMillis(at),
            kind: wpp::client::SampleKind::BatteryState,
            value: v,
            quality: None,
            source: Source::Live,
            window_secs: None,
            context: None,
        };
        store
            .store(
                device,
                &[
                    state(1_000, 2),
                    state(2_000, 0),
                    state(3_000, 0),
                    state(4_000, 2),
                    state(5_000, 0),
                    state(6_000, 0),
                ],
            )
            .unwrap();

        assert_eq!(
            store.charge_periods(device, UnixMillis(0), UnixMillis(6_000)).unwrap(),
            vec![
                ChargePeriod { from: UnixMillis(2_000), to: Some(UnixMillis(4_000)) },
                ChargePeriod { from: UnixMillis(5_000), to: None },
            ],
            "the last charge is still running, so it has no end"
        );

        assert_eq!(
            store.charge_periods(device, UnixMillis(2_500), UnixMillis(4_500)).unwrap(),
            vec![ChargePeriod { from: UnixMillis(2_500), to: Some(UnixMillis(4_000)) }]
        );
    }

    fn battery(at: i64, value: i64) -> Record {
        Record::Sample {
            measured_at: UnixMillis(at),
            kind: SampleKind::BatteryPercent,
            value,
            quality: None,
            source: Source::Live,
            window_secs: None,
            context: None,
        }
    }

    #[test]
    fn a_level_that_is_not_moving_is_stored_every_ten_minutes() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let batch: Vec<Record> = (0..90)
            .map(|i| battery(i * 20_000, if i < 60 { 84 } else { 83 }))
            .collect();
        store.store(device, &batch).unwrap();

        let kept: Vec<(i64, i64)> = store
            .series(device, SampleKind::BatteryPercent, UnixMillis(0), UnixMillis(1_800_000), 1000)
            .unwrap()
            .iter()
            .map(|p| (p.at.0, p.value))
            .collect();
        assert_eq!(
            kept,
            vec![(0, 84), (600_000, 84), (1_200_000, 83)],
            "the first reading, a restatement ten minutes on, then the change"
        );
    }

    #[test]
    fn a_repeat_arriving_in_a_later_batch_is_still_dropped() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        for i in 0..40 {
            store.store(device, &[battery(i * 20_000, 84)]).unwrap();
        }
        assert_eq!(
            store.count("sample").unwrap(),
            2,
            "the first reading and the ten-minute restatement"
        );
    }

    #[test]
    fn instants_and_stored_series_pass_through_untouched() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[
                    sample(1_000, 62, Source::Live),
                    sample(21_000, 62, Source::Live),
                    Record::Sample {
                        measured_at: UnixMillis(1_000),
                        kind: SampleKind::BatteryPercent,
                        value: 84,
                        quality: None,
                        source: Source::Stored,
                        window_secs: None,
                        context: None,
                    },
                    Record::Sample {
                        measured_at: UnixMillis(21_000),
                        kind: SampleKind::BatteryPercent,
                        value: 84,
                        quality: None,
                        source: Source::Stored,
                        window_secs: None,
                        context: None,
                    },
                ],
            )
            .unwrap();
        assert_eq!(store.count("sample").unwrap(), 4);
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let mut store = Store::open_in_memory().unwrap();
        let err = store.store(DeviceId(999), &[sample(1000, 62, Source::Stored)]);
        assert!(
            matches!(
                err,
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == rusqlite::ErrorCode::ConstraintViolation
            ),
            "an unknown device must be rejected: {err:?}"
        );
    }

    #[test]
    fn deleting_a_running_workout_takes_everything_since_it_started() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .store(
                device,
                &[Record::WorkoutStarted {
                    started_at: UnixTime(1000),
                    subcategory: 16,
                }],
            )
            .unwrap();
        store.mark_set(device, UnixMillis(900_000), SetBoundary::Start).unwrap();
        store.mark_set(device, UnixMillis(1_020_000), SetBoundary::Start).unwrap();

        let id = store.workouts(device, 10).unwrap()[0].id;
        store.delete_workout(device, id).unwrap();

        assert_eq!(store.count("workout").unwrap(), 0);
        assert_eq!(store.count("marker").unwrap(), 1, "the one before it stays");
    }

    #[test]
    fn an_ecg_row_that_cannot_be_a_recording_is_an_error_rather_than_a_clamp() {
        use wpp::objects::{StoredMeasureMeta, StoredSignalMeta, StoredSignalMetaExtend};
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let signal = Signal {
            meta: StoredSignalMeta {
                r#type: 7,
                sampling_freq: 300,
                format: 0,
                size: 2,
                resolution: 14,
                channel: 0,
            },
            extend: StoredSignalMetaExtend::default(),
            units: None,
            measure: Some(StoredMeasureMeta::default()),
            measures: Vec::new(),
            data: vec![1, 0],
        };
        store
            .store(
                device,
                &[Record::Ecg {
                    measured_at: UnixTime(1000),
                    signal: Box::new(signal),
                }],
            )
            .unwrap();

        let id = store.ecgs(device).unwrap().rows[0].id;
        assert!(matches!(store.ecg(id), Err(rusqlite::Error::FromSqlConversionFailure(..))));
    }

    #[test]
    fn an_ecg_with_no_sampling_rate_is_reported_and_the_rest_still_listed() {
        use wpp::objects::{StoredMeasureMeta, StoredSignalMeta, StoredSignalMetaExtend};
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let recording = |at: i64, sampling_freq: u16| Record::Ecg {
            measured_at: UnixTime(at),
            signal: Box::new(Signal {
                meta: StoredSignalMeta {
                    r#type: 7,
                    sampling_freq,
                    format: 0,
                    size: 2,
                    resolution: 14,
                    channel: 1,
                },
                extend: StoredSignalMetaExtend::default(),
                units: None,
                measure: Some(StoredMeasureMeta::default()),
                measures: Vec::new(),
                data: vec![1, 0],
            }),
        };
        store
            .store(device, &[recording(1000, 300), recording(2000, 0), recording(3000, 500)])
            .unwrap();

        let listed = store.ecgs(device).unwrap();
        let readable: Vec<UnixMillis> = listed.rows.iter().map(|row| row.measured_at).collect();
        assert_eq!(readable, vec![UnixTime(3000).to_millis(), UnixTime(1000).to_millis()]);
        assert_eq!(listed.unreadable.len(), 1);
        assert_eq!(listed.unreadable[0].fault, EcgFault::SamplingRate(0));
    }

    #[test]
    fn a_reading_with_no_size_or_rate_says_so_and_one_with_both_is_read() {
        let row = |sampling_hz: i64, sample_bytes: i64| AfibReadingRow {
            id: 9,
            measured_at: UnixMillis(0),
            duration: Duration::from_secs(30),
            sampling_hz,
            sample_bytes,
            samples: vec![100, 50],
            attrib: None,
        };
        assert_eq!(row(100, 1).intervals().unwrap(), vec![Millis(1000.0), Millis(500.0)]);
        for (sampling_hz, sample_bytes) in [(0, 1), (100, 0), (65_536, 1)] {
            assert_eq!(
                row(sampling_hz, sample_bytes).intervals(),
                Err(UnreadableReading {
                    id: 9,
                    sampling_hz,
                    sample_bytes
                })
            );
        }
    }

    #[test]
    fn a_delta_coded_ecg_is_kept_but_not_offered() {
        use wpp::objects::{StoredMeasureMeta, StoredSignalMeta, StoredSignalMetaExtend};
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let signal = Signal {
            meta: StoredSignalMeta {
                r#type: 7,
                sampling_freq: 300,
                format: SampleFormat::DELTA_META,
                size: 2,
                resolution: 14,
                channel: 1,
            },
            extend: StoredSignalMetaExtend::default(),
            units: None,
            measure: Some(StoredMeasureMeta::default()),
            measures: Vec::new(),
            data: vec![1, 0],
        };
        store
            .store(
                device,
                &[Record::Ecg {
                    measured_at: UnixTime(1000),
                    signal: Box::new(signal),
                }],
            )
            .unwrap();

        assert_eq!(store.count("ecg").unwrap(), 1);
        let listed = store.ecgs(device).unwrap();
        assert!(listed.rows.is_empty());
        assert_eq!(listed.unreadable.len(), 1);
        assert_eq!(listed.unreadable[0].fault, EcgFault::DeltaCoded);
    }

    #[test]
    fn a_signal_type_that_is_no_ecg_lead_is_kept_and_named() {
        use wpp::objects::{StoredMeasureMeta, StoredSignalMeta, StoredSignalMetaExtend};
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let signal = Signal {
            meta: StoredSignalMeta {
                r#type: 9_999,
                sampling_freq: 300,
                format: 0,
                size: 2,
                resolution: 14,
                channel: 1,
            },
            extend: StoredSignalMetaExtend::default(),
            units: None,
            measure: Some(StoredMeasureMeta::default()),
            measures: Vec::new(),
            data: vec![1, 0],
        };
        store
            .store(
                device,
                &[Record::Ecg {
                    measured_at: UnixTime(1000),
                    signal: Box::new(signal),
                }],
            )
            .unwrap();
        let listed = store.ecgs(device).unwrap();
        assert!(listed.rows.is_empty());
        assert_eq!(listed.unreadable[0].fault, EcgFault::NotAnEcgSignal(9_999));
    }

    #[test]
    fn an_end_with_no_start_on_file_makes_no_row_and_is_named() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let unstarted = store
            .store(
                device,
                &[Record::WorkoutEnded {
                    started_at: UnixTime(1000),
                    ended_at: UnixTime(2000),
                    paused_secs: 0,
                }],
            )
            .unwrap();
        assert_eq!(unstarted, vec![StoreAnomaly::UnstartedWorkout { started_at: UnixTime(1000) }]);
        assert_eq!(store.count("workout").unwrap(), 0);
    }

    #[test]
    fn a_watermark_never_moves_backwards() {
        let store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .set_watermark(device, Stream::Vasistas(8), UnixTime(5000))
            .unwrap();
        store
            .set_watermark(device, Stream::Vasistas(8), UnixTime(4000))
            .unwrap();
        assert_eq!(
            store.watermarks(device, &[Stream::Vasistas(8)]).unwrap(),
            vec![(Stream::Vasistas(8), UnixTime(5000))]
        );
    }

    #[test]
    fn a_window_too_long_for_reads_to_find_is_kept_and_named() {
        let mut store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        let duration = Duration::from_secs(LONGEST_WINDOW_SECS + 1);
        let anomalies = store
            .store(
                device,
                &[Record::Activity(Minute { duration, ..Minute::opened(UnixTime(1000)) })],
            )
            .unwrap();
        assert_eq!(
            anomalies,
            vec![StoreAnomaly::OverlongWindow { started_at: UnixTime(1000), duration }]
        );
        assert_eq!(store.activity_minutes(device, UnixTime(0), UnixTime(2000)).unwrap().len(), 1);
    }

    #[test]
    fn a_window_of_negative_length_is_corrupt() {
        let store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO activity_minute (device_id, started_at, duration_secs, sleep_level) VALUES (?1, 1000, -60, 1)",
                params![device],
            )
            .unwrap();
        assert!(matches!(
            store.activity_minutes(device, UnixTime(900), UnixTime(2000)),
            Err(Error::FromSqlConversionFailure(1, _, _))
        ));
        assert!(matches!(
            store.sleep_minutes(device, UnixTime(900), UnixTime(2000)),
            Err(Error::FromSqlConversionFailure(1, _, _))
        ));
    }

    #[test]
    fn a_walk_already_on_file_is_found_under_its_old_key() {
        let store = Store::open_in_memory().unwrap();
        let device = store.device(&Mac::parse("a4:7e:fa:44:d6:10").unwrap()).unwrap();
        store
            .connection()
            .execute_batch(&format!(
                "INSERT INTO sync_state (device_id, category, synced_through)
                 VALUES ({0}, 0, 10), ({0}, 255, 20), ({0}, 8, 30)",
                device.0
            ))
            .unwrap();
        assert_eq!(
            store
                .watermarks(device, &[Stream::Body, Stream::Activity, Stream::Vasistas(8)])
                .unwrap(),
            vec![
                (Stream::Body, UnixTime(10)),
                (Stream::Activity, UnixTime(20)),
                (Stream::Vasistas(8), UnixTime(30)),
            ]
        );
    }
}
