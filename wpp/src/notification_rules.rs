//! Which of the phone's notifications are passed on to the watch. Nothing is
//! passed on unless a rule admits it, so an empty rule set keeps the watch
//! quiet.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AppId(String);

impl AppId {
    pub fn parse(raw: &str) -> Result<AppId, RuleError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(RuleError::EmptyApp);
        }
        Ok(AppId(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The name a messaging app shows for whoever wrote, compared exactly as the
/// app spells it: a looser match would let a second contact with a similar
/// name through.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SenderName(String);

impl SenderName {
    pub fn parse(raw: &str) -> Result<SenderName, RuleError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(RuleError::EmptySender);
        }
        Ok(SenderName(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Weekday {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl Weekday {
    pub const ALL: [Weekday; 7] = [
        Weekday::Monday,
        Weekday::Tuesday,
        Weekday::Wednesday,
        Weekday::Thursday,
        Weekday::Friday,
        Weekday::Saturday,
        Weekday::Sunday,
    ];

    fn bit(self) -> u8 {
        1 << self as u8
    }

    fn previous(self) -> Weekday {
        Weekday::ALL[(self as usize + 6) % 7]
    }
}

/// A non-empty set of days.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Weekdays(u8);

impl Weekdays {
    pub fn of(days: &[Weekday]) -> Result<Weekdays, RuleError> {
        let bits = days.iter().fold(0, |bits, day| bits | day.bit());
        Weekdays::from_bits(bits)
    }

    pub fn from_bits(bits: u8) -> Result<Weekdays, RuleError> {
        if bits == 0 || bits & 0x80 != 0 {
            return Err(RuleError::Days(bits));
        }
        Ok(Weekdays(bits))
    }

    pub fn bits(self) -> u8 {
        self.0
    }

    pub fn contains(self, day: Weekday) -> bool {
        self.0 & day.bit() != 0
    }

    pub fn days(self) -> Vec<Weekday> {
        Weekday::ALL.into_iter().filter(|d| self.contains(*d)).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MinuteOfDay(u16);

impl MinuteOfDay {
    pub const MINUTES_PER_DAY: u16 = 24 * 60;

    pub fn new(minute: u16) -> Result<MinuteOfDay, RuleError> {
        if minute >= MinuteOfDay::MINUTES_PER_DAY {
            return Err(RuleError::Minute(minute));
        }
        Ok(MinuteOfDay(minute))
    }

    pub fn get(self) -> u16 {
        self.0
    }
}

/// From `start` up to but not including `end`. An `end` at or before `start`
/// runs past midnight, and the part after midnight still belongs to the day
/// the window opened on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DailyWindow {
    start: MinuteOfDay,
    end: MinuteOfDay,
}

impl DailyWindow {
    pub fn new(start: MinuteOfDay, end: MinuteOfDay) -> Result<DailyWindow, RuleError> {
        if start == end {
            return Err(RuleError::EmptyWindow(start.0));
        }
        Ok(DailyWindow { start, end })
    }

    pub fn start(self) -> MinuteOfDay {
        self.start
    }

    pub fn end(self) -> MinuteOfDay {
        self.end
    }

    fn crosses_midnight(self) -> bool {
        self.end < self.start
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hours {
    AllDay,
    Between(DailyWindow),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    Always,
    Weekly { days: Weekdays, hours: Hours },
}

impl Schedule {
    fn covers(self, at: LocalMoment) -> bool {
        let (days, hours) = match self {
            Schedule::Always => return true,
            Schedule::Weekly { days, hours } => (days, hours),
        };
        let window = match hours {
            Hours::AllDay => return days.contains(at.weekday),
            Hours::Between(window) => window,
        };
        if !window.crosses_midnight() {
            return days.contains(at.weekday) && window.start <= at.minute && at.minute < window.end;
        }
        let opened_today = days.contains(at.weekday) && at.minute >= window.start;
        let opened_yesterday = days.contains(at.weekday.previous()) && at.minute < window.end;
        opened_today || opened_yesterday
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Senders {
    Anyone,
    Only(Vec<SenderName>),
}

impl Senders {
    pub fn only(names: Vec<SenderName>) -> Result<Senders, RuleError> {
        if names.is_empty() {
            return Err(RuleError::NoSenders);
        }
        Ok(Senders::Only(names))
    }

    fn admit(&self, sender: Option<&SenderName>) -> bool {
        match self {
            Senders::Anyone => true,
            Senders::Only(names) => sender.is_some_and(|s| names.contains(s)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub app: AppId,
    pub senders: Senders,
    pub schedule: Schedule,
}

impl Rule {
    fn admits(&self, arrival: &Arrival) -> bool {
        self.app == arrival.app
            && self.senders.admit(arrival.sender.as_ref())
            && self.schedule.covers(arrival.at)
    }
}

/// The phone's wall clock when a notification arrived, which is what a
/// schedule like "weekdays from 16:00" means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalMoment {
    pub weekday: Weekday,
    pub minute: MinuteOfDay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arrival {
    pub app: AppId,
    pub sender: Option<SenderName>,
    pub at: LocalMoment,
}

pub fn admits(rules: &[Rule], arrival: &Arrival) -> bool {
    rules.iter().any(|rule| rule.admits(arrival))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleError {
    EmptyApp,
    EmptySender,
    NoSenders,
    Days(u8),
    Minute(u16),
    EmptyWindow(u16),
}

impl fmt::Display for RuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuleError::EmptyApp => write!(f, "a rule has to name an app"),
            RuleError::EmptySender => write!(f, "a sender's name cannot be blank"),
            RuleError::NoSenders => write!(f, "a rule limited to senders has to name one"),
            RuleError::Days(bits) => write!(f, "{bits:#04x} is not a set of days"),
            RuleError::Minute(m) => write!(f, "minute {m} is past the end of the day"),
            RuleError::EmptyWindow(m) => write!(f, "a window opening and closing at minute {m} is empty"),
        }
    }
}

impl std::error::Error for RuleError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn minute(h: u16, m: u16) -> MinuteOfDay {
        MinuteOfDay::new(h * 60 + m).unwrap()
    }

    fn at(weekday: Weekday, h: u16, m: u16) -> LocalMoment {
        LocalMoment {
            weekday,
            minute: minute(h, m),
        }
    }

    fn weekdays() -> Weekdays {
        Weekdays::of(&Weekday::ALL[..5]).unwrap()
    }

    fn telegram_from_alice_after_work() -> Rule {
        Rule {
            app: AppId::parse("org.telegram.messenger").unwrap(),
            senders: Senders::only(vec![SenderName::parse("Alice").unwrap()]).unwrap(),
            schedule: Schedule::Weekly {
                days: weekdays(),
                hours: Hours::Between(DailyWindow::new(minute(16, 0), minute(19, 0)).unwrap()),
            },
        }
    }

    fn arrival(app: &str, sender: Option<&str>, at: LocalMoment) -> Arrival {
        Arrival {
            app: AppId::parse(app).unwrap(),
            sender: sender.map(|s| SenderName::parse(s).unwrap()),
            at,
        }
    }

    #[test]
    fn nothing_is_admitted_without_rules() {
        let a = arrival("org.telegram.messenger", Some("Alice"), at(Weekday::Monday, 17, 0));
        assert!(!admits(&[], &a));
    }

    #[test]
    fn one_sender_on_one_app_inside_weekday_hours() {
        let rules = [telegram_from_alice_after_work()];
        let telegram = "org.telegram.messenger";
        assert!(admits(&rules, &arrival(telegram, Some("Alice"), at(Weekday::Wednesday, 16, 0))));
        assert!(admits(&rules, &arrival(telegram, Some("Alice"), at(Weekday::Friday, 18, 59))));
        assert!(!admits(&rules, &arrival(telegram, Some("Alice"), at(Weekday::Friday, 19, 0))));
        assert!(!admits(&rules, &arrival(telegram, Some("Alice"), at(Weekday::Monday, 15, 59))));
        assert!(!admits(&rules, &arrival(telegram, Some("Alice"), at(Weekday::Saturday, 17, 0))));
        assert!(!admits(&rules, &arrival(telegram, Some("Bob"), at(Weekday::Monday, 17, 0))));
        assert!(!admits(&rules, &arrival(telegram, None, at(Weekday::Monday, 17, 0))));
        assert!(!admits(&rules, &arrival("com.whatsapp", Some("Alice"), at(Weekday::Monday, 17, 0))));
    }

    #[test]
    fn any_matching_rule_admits() {
        let rules = [
            telegram_from_alice_after_work(),
            Rule {
                app: AppId::parse("com.whatsapp").unwrap(),
                senders: Senders::Anyone,
                schedule: Schedule::Always,
            },
        ];
        assert!(admits(&rules, &arrival("com.whatsapp", None, at(Weekday::Sunday, 3, 0))));
        assert!(admits(&rules, &arrival("org.telegram.messenger", Some("Alice"), at(Weekday::Monday, 17, 0))));
    }

    #[test]
    fn a_window_past_midnight_belongs_to_the_day_it_opened() {
        let rule = Rule {
            app: AppId::parse("a").unwrap(),
            senders: Senders::Anyone,
            schedule: Schedule::Weekly {
                days: Weekdays::of(&[Weekday::Friday]).unwrap(),
                hours: Hours::Between(DailyWindow::new(minute(22, 0), minute(2, 0)).unwrap()),
            },
        };
        let rules = [rule];
        assert!(admits(&rules, &arrival("a", None, at(Weekday::Friday, 23, 0))));
        assert!(admits(&rules, &arrival("a", None, at(Weekday::Saturday, 1, 59))));
        assert!(!admits(&rules, &arrival("a", None, at(Weekday::Saturday, 2, 0))));
        assert!(!admits(&rules, &arrival("a", None, at(Weekday::Saturday, 23, 0))));
        assert!(!admits(&rules, &arrival("a", None, at(Weekday::Friday, 1, 0))));
    }

    #[test]
    fn sunday_wraps_into_monday() {
        let rules = [Rule {
            app: AppId::parse("a").unwrap(),
            senders: Senders::Anyone,
            schedule: Schedule::Weekly {
                days: Weekdays::of(&[Weekday::Sunday]).unwrap(),
                hours: Hours::Between(DailyWindow::new(minute(23, 0), minute(1, 0)).unwrap()),
            },
        }];
        assert!(admits(&rules, &arrival("a", None, at(Weekday::Monday, 0, 30))));
        assert!(!admits(&rules, &arrival("a", None, at(Weekday::Sunday, 0, 30))));
    }

    #[test]
    fn all_day_follows_the_days_alone() {
        let rules = [Rule {
            app: AppId::parse("a").unwrap(),
            senders: Senders::Anyone,
            schedule: Schedule::Weekly {
                days: Weekdays::of(&[Weekday::Saturday, Weekday::Sunday]).unwrap(),
                hours: Hours::AllDay,
            },
        }];
        assert!(admits(&rules, &arrival("a", None, at(Weekday::Saturday, 0, 0))));
        assert!(admits(&rules, &arrival("a", None, at(Weekday::Sunday, 23, 59))));
        assert!(!admits(&rules, &arrival("a", None, at(Weekday::Monday, 12, 0))));
    }

    #[test]
    fn malformed_parts_are_refused() {
        assert_eq!(AppId::parse("  "), Err(RuleError::EmptyApp));
        assert_eq!(SenderName::parse(""), Err(RuleError::EmptySender));
        assert_eq!(Senders::only(vec![]), Err(RuleError::NoSenders));
        assert_eq!(Weekdays::of(&[]), Err(RuleError::Days(0)));
        assert_eq!(Weekdays::from_bits(0x80), Err(RuleError::Days(0x80)));
        assert_eq!(MinuteOfDay::new(1440), Err(RuleError::Minute(1440)));
        assert_eq!(
            DailyWindow::new(minute(9, 0), minute(9, 0)),
            Err(RuleError::EmptyWindow(540))
        );
    }

    #[test]
    fn names_are_trimmed_but_otherwise_exact() {
        assert_eq!(SenderName::parse(" Alice ").unwrap(), SenderName::parse("Alice").unwrap());
        assert_ne!(SenderName::parse("alice").unwrap(), SenderName::parse("Alice").unwrap());
    }

    #[test]
    fn weekdays_round_trip_through_bits() {
        let days = Weekdays::of(&[Weekday::Monday, Weekday::Sunday]).unwrap();
        assert_eq!(days.bits(), 0b100_0001);
        assert_eq!(Weekdays::from_bits(days.bits()).unwrap().days(), vec![Weekday::Monday, Weekday::Sunday]);
    }
}
