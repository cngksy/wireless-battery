//! Audeze Maxwell and Maxwell 2 headsets over their 2.4 GHz dongles (VID 3329).
//!
//! Protocol from HeadsetControl (GPL-3.0, github.com/Sapd/HeadsetControl, lib/devices/
//! audeze_maxwell_device.hpp, recovered from Audeze's app and a USB capture; it lists the Maxwell 2's
//! 4B29 / 4B28) and HaloBattery (MIT, github.com/HeyOkay/HaloBattery, providers/audeze.py, measured
//! on a Maxwell dongle 4B19); implemented here from those facts. Vendor collection FF13:0001,
//! 62-byte reports:
//!
//!   output 06 <len> 80 <fragment>          80 = to the headset through the dongle,
//!                                          00 = to the headset itself, on its USB cable
//!   input  07 <len> .. <fragment>          fetched with GetInputReport; len 0 = nothing new yet
//!   the fragments form messages  05 <type> <len lo> <len hi> <body>
//!   battery  request 05 5A 03 00 D6 0C 00
//!            reply   05 5B 03 00 D6 0C <status>, then 05 5D 05 00 D6 0C 00 00 <percent>
//!
//! The input report is polled every 50 ms for up to 1.25 s, like Audeze's app does; Audeze HQ polls
//! the same dongle and can take a reply, so the read is tried up to three times. No reply: the
//! headset is off.
//!
//! A Maxwell dongle can get stuck: it keeps playing audio but answers every request with an empty
//! report until it is replugged (HeadsetControl issues #460 and #573; seen on a 4B29 dongle after the
//! headset was switched on). It then does not answer about itself either, which tells it from a
//! headset that is off. So after a failed read the dongle is asked for its own firmware version:
//!   request 05 5A 03 00 07 1C 00 on route 00, answered in about 50 ms (4B29: v1.0.2.59)
//!
//! No reply carries a charging flag. On a USB-C data cable the headset shows up as a USB device of
//! its own, next to the dongle, and charges: its presence is the charging state (found by
//! audezeforlinux, MIT, github.com/junaydirfan/audezeforlinux, docs/PROTOCOL.md, and MaxwellBattery,
//! github.com/FafaWanji/MaxwellBattery).
//!
//! On a wall charger there is no such device, so for the Maxwell 2 charging is estimated from the
//! level, which follows the cell voltage. Measured on a 4B29 headset: 57 % became 67 % within 40 s of
//! connecting a charger, then rose 1 % every 40 to 80 s; removing it took 70 % to 61 % in 55 s. The
//! settings that can be read (HeadsetControl's keys and parameters) stayed the same throughout.
use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::{self, HidColl, HidDev};
use crate::util::{Deadline, hex4, sleep_ms};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const VID: u16 = 0x3329;
const MODELS: [(u16, &str); 4] = [
    (0x4B19, "Audeze Maxwell"),
    (0x4B18, "Audeze Maxwell (Xbox)"),
    (0x4B29, "Audeze Maxwell 2"),
    (0x4B28, "Audeze Maxwell 2 (Xbox)"),
];
const ROUTE_DONGLE: u8 = 0x80;
const ROUTE_CABLE: u8 = 0x00;
const ROUTE_DONGLE_ITSELF: u8 = 0x00;
const ATTEMPTS: usize = 3;
const REPLY_MS: u64 = 1250;
const POLL_MS: u64 = 50;

/// A level this much above the lowest of the last RISE_WINDOW means a charger was connected.
const RISE: i32 = 3;
const RISE_WINDOW: Duration = Duration::from_secs(10 * 60);
/// A level this much below the highest one since then means it was removed.
const DROP: i32 = 2;
/// Below 100 % a connected charger keeps raising the level; without a rise for this long it is gone.
const FLAT: Duration = Duration::from_secs(30 * 60);

/// The valid fragment of an input report (`07 <len> <route> <fragment>`).
pub fn fragment(r: &[u8]) -> &[u8] {
    if r.len() < 3 || r[0] != 0x07 {
        return &[];
    }
    let len = r[1] as usize;
    if 3 + len > r.len() { &[] } else { &r[3..3 + len] }
}

/// Takes complete messages off the front of `stream`; Some(Some(level)) for the battery result,
/// Some(None) when the headset refused the read.
pub fn take_battery(stream: &mut Vec<u8>) -> Option<Option<i32>> {
    loop {
        while !stream.is_empty() && stream[0] != 0x05 {
            stream.remove(0);
        }
        if stream.len() < 4 {
            return None;
        }
        let size = 4 + u16::from_le_bytes([stream[2], stream[3]]) as usize;
        if size > 1024 {
            stream.remove(0);
            continue;
        }
        if stream.len() < size {
            return None;
        }
        let m: Vec<u8> = stream.drain(..size).collect();
        let battery = m.len() >= 6 && m[4..6] == [0xD6, 0x0C];
        if battery && m[1] == 0x5D && m.len() > 8 {
            return Some(Some((m[8] as i32).min(100)));
        }
        if battery && m[1] == 0x5B && m.len() > 6 && m[6] != 0 {
            return Some(None);
        }
    }
}

fn read(c: &HidColl, route: u8) -> Option<i32> {
    let request = [0x06, 0x07, route, 0x05, 0x5A, 0x03, 0x00, 0xD6, 0x0C, 0x00];
    let d = HidDev::open(c)?;
    for _ in 0..ATTEMPTS {
        if !d.write(&request) {
            return None;
        }
        let end = Deadline::in_ms(REPLY_MS);
        let mut stream = Vec::new();
        while !end.passed() {
            sleep_ms(POLL_MS);
            let r = d.get_input_report(0x07)?;
            stream.extend_from_slice(fragment(&r));
            if let Some(level) = take_battery(&mut stream) {
                return level;
            }
        }
    }
    None
}

/// Whether the dongle answers a question about itself; None when it could not be asked. Any message
/// counts: another program may have taken the reply meant for this one.
fn dongle_answers(c: &HidColl) -> Option<bool> {
    let d = HidDev::open(c)?;
    for _ in 0..2 {
        if !d.write(&[0x06, 0x07, ROUTE_DONGLE_ITSELF, 0x05, 0x5A, 0x03, 0x00, 0x07, 0x1C, 0x00]) {
            return None;
        }
        let end = Deadline::in_ms(REPLY_MS);
        while !end.passed() {
            sleep_ms(POLL_MS);
            if !fragment(&d.get_input_report(0x07)?).is_empty() {
                return Some(true);
            }
        }
    }
    Some(false)
}

/// A dongle that just connected may be silent for a moment; it only counts as stuck after this long.
const STUCK_AFTER: Duration = Duration::from_secs(45);
static SILENT_SINCE: Mutex<Option<HashMap<u16, Instant>>> = Mutex::new(None);

/// Notes whether the dongle is silent now; true once it has been for STUCK_AFTER.
fn is_stuck(silent_since: &mut HashMap<u16, Instant>, pid: u16, silent: bool, now: Instant) -> bool {
    if !silent {
        silent_since.remove(&pid);
        return false;
    }
    now.duration_since(*silent_since.entry(pid).or_insert(now)) >= STUCK_AFTER
}

/// Estimates from the level alone whether the headset is on a charger.
#[derive(Default)]
pub struct Trend {
    recent: VecDeque<(Instant, i32)>,
    /// Highest level since the charger was noticed, and when it was reached; None = no charger.
    peak: Option<(Instant, i32)>,
}

impl Trend {
    pub fn update(&mut self, now: Instant, level: i32) -> bool {
        if let Some((at, peak)) = self.peak {
            if level > peak {
                self.peak = Some((now, level));
            } else if level <= peak - DROP || (level < 100 && now.duration_since(at) >= FLAT) {
                *self = Self::default();
            }
        }
        self.recent.retain(|(at, _)| now.duration_since(*at) <= RISE_WINDOW);
        self.recent.push_back((now, level));
        if self.peak.is_none() && self.recent.iter().any(|(_, low)| level >= low + RISE) {
            self.peak = Some((now, level));
        }
        self.peak.is_some()
    }
}

static TRENDS: Mutex<Option<HashMap<u16, Trend>>> = Mutex::new(None);

/// The dongle that belongs to a headset connected by USB-C, or None when `pid` is no such headset.
/// Pairs: 4B1A / 4B19, 4B1E / 4B18 (Xbox), 4B2A / 4B29 (measured), 4B2E / 4B28 (Xbox).
pub fn dongle_of_cable(pid: u16) -> Option<u16> {
    match pid {
        0x4B1A => Some(0x4B19),
        0x4B1E => Some(0x4B18),
        0x4B2A => Some(0x4B29),
        0x4B2E => Some(0x4B28),
        _ => None,
    }
}

fn is_control(c: &HidColl) -> bool {
    c.page() == 0xFF13 && c.usage() == 0x0001 && c.in_len() >= 16 && c.out_len() >= 16
}

pub fn poll(ctx: &mut PollContext) {
    // From all devices: a quick read's context holds the dongle only.
    let present = crate::device::colls_of_vendor(VID);
    // Unplugging a dongle ends its silence: after a replug it gets the full time to start.
    if let Some(silent_since) = SILENT_SINCE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        silent_since.retain(|pid, _| present.iter().any(|c| c.pid == *pid));
    }
    let wired: Vec<HidColl> = present.into_iter().filter(|c| dongle_of_cable(c.pid).is_some()).collect();
    for (pid, name) in MODELS {
        if ctx.is_claimed(VID, pid) {
            continue;
        }
        let colls = ctx.find(VID, pid, is_control);
        let cable: Vec<&HidColl> = wired.iter().filter(|c| dongle_of_cable(c.pid) == Some(pid)).collect();
        // A quick read that asked for neither of them must not report the headset.
        if colls.is_empty() && !cable.iter().any(|c| ctx.colls.iter().any(|asked| asked.pid == c.pid && asked.vid == VID)) {
            continue;
        }
        // "… Dongle": no headset linked (the dongle would answer its last value).
        let linked = colls.first().is_some_and(|c| !hid::product_string(c).to_lowercase().contains("dongle"));
        let wireless = linked.then(|| colls.iter().find_map(|c| read(c, ROUTE_DONGLE))).flatten();
        // Switched off, the headset still answers over the cable.
        let level = wireless.or_else(|| cable.iter().copied().filter(|c| is_control(c)).find_map(|c| read(c, ROUTE_CABLE)));
        let (source, via) = match cable.first() {
            Some(c) if wireless.is_none() => (c.pid, "USB cable"),
            _ => (pid, "2.4 GHz dongle"),
        };
        let charging = {
            let mut trends = TRENDS.lock().unwrap_or_else(|e| e.into_inner());
            let trends = trends.get_or_insert_default();
            if !cable.is_empty() || !linked {
                // The cable is certain, and a headset that was off may have been charged meanwhile.
                trends.remove(&pid);
                !cable.is_empty() && level.is_some()
            } else {
                // Only measured on the Maxwell 2. A missed answer leaves the estimate as it was.
                pid & 0xFFF0 == 0x4B20 && level.is_some_and(|level| trends.entry(pid).or_default().update(Instant::now(), level))
            }
        };
        let silent = linked && level.is_none() && colls.first().and_then(dongle_answers) == Some(false);
        let stuck = is_stuck(SILENT_SINCE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default(), pid, silent, Instant::now());
        ctx.add(
            DeviceStatus {
                key: format!("audeze:{}", hex4(pid)),
                name: name.into(),
                kind: DeviceKind::Headset,
                via: via.into(),
                percent: level.unwrap_or(-1),
                charging,
                full: charging && level == Some(100),
                connected: level.is_some(),
                stuck,
                hw: Some((VID, source)),
                grace_sec: 60,
                ..Default::default()
            },
            VID,
            pid,
        );
        for c in cable {
            ctx.claim(VID, c.pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cable_products_belong_to_their_dongle() {
        assert_eq!(dongle_of_cable(0x4B1A), Some(0x4B19));
        assert_eq!(dongle_of_cable(0x4B1E), Some(0x4B18));
        assert_eq!(dongle_of_cable(0x4B2A), Some(0x4B29));
        assert_eq!(dongle_of_cable(0x4B2E), Some(0x4B28));
        // The dongles themselves and other Audeze products are not a cable.
        for pid in [0x4B18, 0x4B19, 0x4B28, 0x4B29, 0x4BA8, 0x4B00] {
            assert_eq!(dongle_of_cable(pid), None);
        }
    }

    /// Level changes recorded on a Maxwell 2 (seconds, %): wall charger connected at about 70 s and
    /// removed at about 335 s.
    const RECORDED: [(u64, i32); 22] = [
        (0, 57), (71, 58), (77, 59), (79, 60), (83, 61), (87, 62), (89, 63), (93, 64), (101, 66), (111, 67), (148, 68),
        (213, 69), (296, 70), (338, 69), (340, 68), (345, 67), (349, 66), (355, 65), (361, 64), (365, 63), (373, 62), (391, 61),
    ];

    #[test]
    fn charger_is_noticed_and_its_removal_too() {
        // The app reads once a minute; try every moment the first read can fall on.
        for first in 0..60 {
            let start = Instant::now();
            let mut trend = Trend::default();
            for at in (first..=520).step_by(60) {
                let level = RECORDED.iter().rev().find(|(since, _)| *since <= at).unwrap().1;
                let charging = trend.update(start + Duration::from_secs(at), level);
                match at {
                    0..70 => assert!(!charging, "before the charger, first read {first}, at {at}"),
                    150..335 => assert!(charging, "on the charger, first read {first}, at {at}"),
                    400.. => assert!(!charging, "after the charger, first read {first}, at {at}"),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn use_on_battery_is_not_a_charger() {
        let start = Instant::now();
        let mut trend = Trend::default();
        // 1 % less every 40 minutes, and the reading wavers by up to 2 %.
        for minute in 0..1200 {
            let level = 90 - minute / 40 + [0, 1, 0, -1][minute as usize % 4];
            assert!(!trend.update(start + Duration::from_secs(minute as u64 * 60), level), "minute {minute}");
        }
    }

    #[test]
    fn a_flat_level_ends_the_estimate_unless_full() {
        let start = Instant::now();
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        for (level, still) in [(95, false), (100, true)] {
            let mut trend = Trend::default();
            assert!(!trend.update(at(0), level - 5));
            assert!(trend.update(at(1), level));
            assert!(trend.update(at(30), level));
            assert_eq!(trend.update(at(32), level), still);
            assert!(!trend.update(at(33), level - 2));
        }
    }

    #[test]
    fn a_dongle_is_stuck_only_after_staying_silent() {
        let (mut silent_since, start) = (HashMap::new(), Instant::now());
        let at = |seconds| start + Duration::from_secs(seconds);
        assert!(!is_stuck(&mut silent_since, 0x4B29, true, at(0)));
        assert!(!is_stuck(&mut silent_since, 0x4B29, true, at(3)));
        assert!(is_stuck(&mut silent_since, 0x4B29, true, at(60)));
        // One answer ends it, and the wait starts over.
        assert!(!is_stuck(&mut silent_since, 0x4B29, false, at(120)));
        assert!(!is_stuck(&mut silent_since, 0x4B29, true, at(180)));
    }

    #[test]
    fn replies() {
        // The acknowledgement and the result in one report, with leftovers after len.
        let mut r = vec![0u8; 62];
        let frag = [0x05, 0x5B, 0x03, 0x00, 0xD6, 0x0C, 0x00, 0x05, 0x5D, 0x05, 0x00, 0xD6, 0x0C, 0x00, 0x00, 66];
        r[0] = 0x07;
        r[1] = frag.len() as u8;
        r[2] = 0x80;
        r[3..3 + frag.len()].copy_from_slice(&frag);
        r[40] = 0x05;
        let mut stream = fragment(&r).to_vec();
        assert_eq!(take_battery(&mut stream), Some(Some(66)));
        // Split over two reports.
        let mut s = frag[..10].to_vec();
        assert_eq!(take_battery(&mut s), None);
        s.extend_from_slice(&frag[10..]);
        assert_eq!(take_battery(&mut s), Some(Some(66)));
        // Refused.
        let mut s = vec![0x05, 0x5B, 0x03, 0x00, 0xD6, 0x0C, 0x02];
        assert_eq!(take_battery(&mut s), Some(None));
        // Nothing new yet.
        let mut z = vec![0u8; 62];
        z[0] = 0x07;
        assert!(fragment(&z).is_empty());
    }
}
