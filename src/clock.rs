//! Master clock and type-safe timestamp units for Clipash (Spec v3.1, B1 & B4).
//!
//! Microsoft Learn unit classification:
//! - `QueryPerformanceCounter()`                  -> [`QpcTicks`] (raw QPC ticks)
//! - `DXGI_OUTDUPL_FRAME_INFO::LastPresentTime`   -> [`QpcTicks`] (raw QPC ticks)
//! - `IAudioCaptureClient::GetBuffer` QPC pos     -> [`HnsTimestamp`] (already 100 ns units)
//! - `WGC::Direct3D11CaptureFrame::SystemRelTime` -> [`HnsTimestamp`] (already 100 ns units)

use windows::core::Result;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// Number of 100-nanosecond intervals (HNS) per second.
pub const HNS_PER_SEC: i64 = 10_000_000;

/// Raw tick count returned by `QueryPerformanceCounter` or DXGI `LastPresentTime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QpcTicks(pub i64);

/// Timestamp in 100-nanosecond (HNS) units, matching WinRT `TimeSpan` and WASAPI
/// `pu64QPCPosition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HnsTimestamp(pub i64);

impl HnsTimestamp {
    /// Wraps a raw 100-nanosecond timestamp value.
    #[allow(dead_code)]
    #[inline]
    pub const fn from_hns(hns: i64) -> Self {
        Self(hns)
    }

    /// Returns the underlying 100-nanosecond value.
    #[inline]
    pub const fn as_hns(self) -> i64 {
        self.0
    }

    /// Computes `self - earlier` in 100-nanosecond units using saturating arithmetic.
    #[inline]
    pub const fn delta_hns(self, earlier: Self) -> i64 {
        self.0.saturating_sub(earlier.0)
    }
}

/// Converts raw QPC ticks into 100-nanosecond units without assuming `qpf == 10_000_000`.
///
/// Uses `i128` intermediate math to avoid overflow on long uptimes when scaling by
/// non-10 MHz frequencies.
#[inline]
pub fn qpc_to_hns(ticks: QpcTicks, qpf: i64) -> HnsTimestamp {
    assert!(qpf > 0, "QueryPerformanceFrequency must be positive");
    if qpf == HNS_PER_SEC {
        HnsTimestamp(ticks.0)
    } else {
        let hns = (ticks.0 as i128 * HNS_PER_SEC as i128) / qpf as i128;
        HnsTimestamp(hns as i64)
    }
}

/// Single master clock backed by Windows `QueryPerformanceCounter`.
#[derive(Debug, Clone, Copy)]
pub struct MasterClock {
    qpf: i64,
}

impl MasterClock {
    /// Queries `QueryPerformanceFrequency` once and constructs the master clock.
    pub fn new() -> Result<Self> {
        let mut qpf: i64 = 0;
        // SAFETY: `qpf` is a valid aligned mutable pointer to an `i64`.
        unsafe {
            QueryPerformanceFrequency(&mut qpf)?;
        }
        Ok(Self::from_frequency(qpf))
    }

    /// Constructs a clock from an explicit frequency (primarily for tests).
    pub fn from_frequency(qpf: i64) -> Self {
        assert!(qpf > 0, "QueryPerformanceFrequency must be positive");
        Self { qpf }
    }

    /// Returns the performance counter frequency in ticks per second.
    #[allow(dead_code)]
    #[inline]
    pub const fn frequency(&self) -> i64 {
        self.qpf
    }

    /// Reads the current raw QPC tick counter.
    pub fn now_ticks(&self) -> Result<QpcTicks> {
        let mut ticks: i64 = 0;
        // SAFETY: `ticks` is a valid aligned mutable pointer to an `i64`.
        unsafe {
            QueryPerformanceCounter(&mut ticks)?;
        }
        Ok(QpcTicks(ticks))
    }

    /// Converts raw QPC ticks into normalized 100-nanosecond units using this clock's frequency.
    #[inline]
    pub fn qpc_to_hns(&self, ticks: QpcTicks) -> HnsTimestamp {
        qpc_to_hns(ticks, self.qpf)
    }

    /// Reads the current timestamp directly in 100-nanosecond units.
    pub fn now_hns(&self) -> Result<HnsTimestamp> {
        Ok(self.qpc_to_hns(self.now_ticks()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_at_10mhz() {
        let clock = MasterClock::from_frequency(10_000_000);
        for ticks in [0_i64, 1, 123_456_789, 86_400 * 10_000_000 * 7] {
            let hns = clock.qpc_to_hns(QpcTicks(ticks));
            assert_eq!(hns, HnsTimestamp(ticks));
        }
    }

    #[test]
    fn converts_non_10mhz_frequencies_without_drift() {
        for qpf in [3_579_545_i64, 14_318_180_i64, 24_000_000_i64] {
            let clock = MasterClock::from_frequency(qpf);
            // Exactly 10 seconds at the given frequency.
            let ticks_10s = QpcTicks(qpf * 10);
            let hns = clock.qpc_to_hns(ticks_10s);
            assert_eq!(hns, HnsTimestamp(10 * HNS_PER_SEC));
            assert_ne!(
                hns.as_hns(),
                ticks_10s.0,
                "assuming identity must fail when qpf != 10 MHz"
            );

            // Fractional timestamp: 123.4567 seconds rounded to nearest tick.
            let ticks = QpcTicks(((qpf as i128 * 1_234_567) / 10_000) as i64);
            let expected = 1_234_567_i64 * 1_000;
            let got = clock.qpc_to_hns(ticks).as_hns();
            let err_hns = (got - expected).abs();
            let max_err_hns = (HNS_PER_SEC / qpf) + 1;
            assert!(
                err_hns <= max_err_hns,
                "qpf={qpf}: err_hns={err_hns} exceeded max_err_hns={max_err_hns}"
            );
        }
    }

    #[test]
    fn no_i64_overflow_on_large_uptime_ticks() {
        let qpf = 24_000_000_i64;
        // ~10 years of uptime in ticks (> i64::MAX / 10_000_000).
        let ten_years_sec = 10_i64 * 365 * 86_400;
        let ticks = QpcTicks(qpf * ten_years_sec);
        let hns = qpc_to_hns(ticks, qpf);
        assert_eq!(hns, HnsTimestamp(ten_years_sec * HNS_PER_SEC));
    }

    #[test]
    fn delta_hns_computation() {
        let t0 = HnsTimestamp::from_hns(100_000);
        let t1 = HnsTimestamp::from_hns(250_000);
        assert_eq!(t1.delta_hns(t0), 150_000);
        assert_eq!(t0.delta_hns(t1), -150_000);
    }

    #[test]
    fn live_master_clock_is_monotonic() {
        let clock = MasterClock::new().expect("MasterClock::new failed");
        assert!(clock.frequency() > 0);
        let t1 = clock.now_hns().expect("first now_hns failed");
        let t2 = clock.now_hns().expect("second now_hns failed");
        assert!(t2 >= t1, "monotonic clock went backwards: {t1:?} -> {t2:?}");
    }
}
