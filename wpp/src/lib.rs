pub mod activity;
pub mod analysis;
pub mod ancs;
pub mod capture;
pub mod client;
pub mod codec;
pub mod commands;
pub mod debug_dump;
pub mod energy;
pub mod frame;
pub mod heart;
pub mod image;
pub mod notification_rules;
pub mod objects;
pub mod pairing;
pub mod rhythm;
pub mod signal;
pub mod sleep;
pub mod spiflash;
pub mod sport;
pub mod track;
pub mod units;
pub mod watch_config;

pub use activity::{Minute, Session};
pub use analysis::{detect_r_peaks, RPeaks};
pub use ancs::{AncsError, ControlPoint, Notification, NotificationCenter, NotificationId};
pub use client::{Action, Client, Credentials, Event, Mac, Record, SampleKind, Secret, Source, Stream};
pub use codec::{ParseError, Reader, WppObjectCodec, Writer};
pub use commands::Command;
pub use energy::{burned, Beat, Sex, Wearer};
pub use frame::{Channel, Frame, FrameError, PROTOCOL_VERSION};
pub use image::{GlyphRequest, IconRequest, ImageFormat, Mono};
pub use objects::WppObject;
pub use pairing::{Pairing, PairingError, PairingState};
pub use signal::{Lead, SampleFormat, Signal, SignalCollector, SignalKind};
pub use track::{Fix, Limits, Track};
pub use units::{Bpm, Celsius, Millis, Millivolts, UnixTime, COUNTS_PER_MILLIVOLT};

#[cfg(test)]
mod generated_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::BatteryStatus;

    #[test]
    fn battery_status_matches_the_apk_layout() {
        let bytes = [
            0x01, 0x05, 0x04, 0x00, 0x0e, 0x05, 0x04, 0x00, 0x0a, 0x3e, 0x02, 0x00, 0x00, 0x10,
            0x54, 0x00, 0x00, 0x00, 0x00,
        ];
        let frame = Frame::parse(&bytes).unwrap();
        assert_eq!(frame.command, Command::CMD_BATTERY_STATUS);
        assert_eq!(
            frame.objects,
            vec![WppObject::BatteryStatus(BatteryStatus {
                battery_percent: 62,
                battery_state: BatteryStatus::BATTERY_STATE_OK,
                battery_mv: 4180,
                reserved: 0,
            })]
        );
        assert_eq!(frame.to_bytes(), bytes);
    }

    #[test]
    fn channel_bits_split_off_the_opcode() {
        let notif = Command::CMD_BATTERY_STATUS.with_channel(Channel::Notification);
        assert_eq!(notif.0, 0x8504);
        assert_eq!(notif.channel(), Some(Channel::Notification));
        assert_eq!(notif.opcode(), Command::CMD_BATTERY_STATUS);
        assert_eq!(notif.opcode_name(), Some("CMD_BATTERY_STATUS"));
    }

    #[test]
    fn unknown_type_ids_keep_their_bytes() {
        let frame = Frame::new(
            Command::CMD_PROBE,
            vec![WppObject::Unknown {
                type_id: 0x3fff,
                data: vec![1, 2, 3],
            }],
        );
        let bytes = frame.to_bytes();
        assert_eq!(Frame::parse(&bytes).unwrap(), frame);
    }

    #[test]
    fn a_short_buffer_is_reported_as_incomplete_not_corrupt() {
        let bytes = [0x01, 0x05, 0x04, 0x00, 0x0e, 0x05];
        assert_eq!(
            Frame::parse(&bytes),
            Err(FrameError::IncompletePayload {
                declared: 14,
                available: 1
            })
        );
        assert_eq!(Frame::declared_len(&bytes), Some(19));
    }
}
