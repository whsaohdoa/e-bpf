//! Classic pcap reading and replay timing.
//!
//! Only classic pcap is supported (no pcapng), only the EN10MB link type
//! (Ethernet), and only the 2.4 file format. The reader is a single-pass
//! streaming parser over any [`Read`]: it never buffers the whole file
//! unless [`preload`] is used, and [`preload`] enforces an explicit byte cap.
//!
//! Time conversion is pure integer arithmetic so replay deadlines are
//! reproducible without floating-point drift:
//!
//! * `--speed X` (`X > 1` faster, `X < 1` slower): with `X = num / den`,
//!   the deadline of a frame is `round((t - t0) * den / num)` nanoseconds
//!   after the loop base. The conversion is applied to the difference from
//!   the loop's first timestamp, so per-frame rounding never accumulates.
//!   The first frame of the trace is the baseline and is due at zero; no
//!   historical time is replayed.
//! * `--rate N`: timestamps are ignored; the 0-based emitted frame `i` is
//!   due at `round(i * 1e9 / N)` nanoseconds.
//!
//! Both divisions round to the nearest nanosecond, ties up
//! (`(x + d/2) / d`), and saturate at `u64::MAX`.
//!
//! `--loop` rebuilds the time base: in speed mode the next loop's first
//! emitted frame is due at the previous loop's last deadline (zero gap, so
//! a trace is periodic with its own duration); in rate mode the uniform
//! spacing simply continues with the global frame index.

use std::{
    fmt,
    io::{self, Read},
    str::FromStr,
};

use crate::frame::{self, Tuple};

/// Largest captured or original frame length accepted from a pcap record.
/// Ethernet frames in classic captures are capped at 65535 octets; anything
/// larger is treated as a corrupt record length.
pub const MAX_FRAME_LEN: u32 = 65_535;

/// Default memory cap for `--preload` (64 MiB).
pub const DEFAULT_PRELOAD_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Byte order of a classic pcap file, derived from its magic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteOrder {
    Little,
    Big,
}

/// Timestamp resolution of a classic pcap file, derived from its magic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Micros,
    Nanos,
}

impl Resolution {
    /// Nanoseconds represented by one unit of the timestamp fraction.
    pub const fn unit_ns(self) -> u64 {
        match self {
            Resolution::Micros => 1_000,
            Resolution::Nanos => 1,
        }
    }
}

/// Convert a classic pcap `(seconds, fraction)` timestamp to nanoseconds
/// since the Unix epoch. Saturates at `u64::MAX`.
pub fn timestamp_ns(secs: u32, frac: u32, resolution: Resolution) -> u64 {
    (secs as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add((frac as u64).saturating_mul(resolution.unit_ns()))
}

/// Validated classic pcap global header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcapHeader {
    pub byte_order: ByteOrder,
    pub resolution: Resolution,
    pub version_major: u16,
    pub version_minor: u16,
    /// Capture snap length. Zero means "unspecified" and disables the
    /// `incl_len <= snaplen` check; values above [`MAX_FRAME_LEN`] are
    /// accepted (tcpdump's default is 262144) because `incl_len` is capped.
    pub snaplen: u32,
    /// Link type; only EN10MB (1) is supported.
    pub linktype: u32,
}

/// A malformed pcap stream. `record` is the 1-based record number and
/// `offset` the byte offset of that record's 16-byte header (or 0 for the
/// global header).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatError {
    pub record: Option<u64>,
    pub offset: u64,
    pub message: String,
}

impl FormatError {
    fn global(message: impl Into<String>) -> Self {
        Self {
            record: None,
            offset: 0,
            message: message.into(),
        }
    }

    fn at_record(record: u64, offset: u64, message: impl Into<String>) -> Self {
        Self {
            record: Some(record),
            offset,
            message: message.into(),
        }
    }
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.record {
            Some(record) => write!(
                f,
                "pcap: record {record} at offset {}: {}",
                self.offset, self.message
            ),
            None => write!(f, "pcap: {} (offset {})", self.message, self.offset),
        }
    }
}

/// Error returned while reading or preloading a pcap file.
#[derive(Debug)]
pub enum Error {
    /// Underlying read failure; mapped to exit code 1 by the CLI.
    Io(io::Error),
    /// Malformed or unsupported pcap; mapped to `InvalidInput` (exit 2).
    Format(FormatError),
    /// `--preload` would exceed its memory cap; mapped to `InvalidInput`.
    PreloadCap { limit: u64, required: u64 },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => e.fmt(f),
            Error::Format(e) => e.fmt(f),
            Error::PreloadCap { limit, required } => write!(
                f,
                "pcap: preload memory cap exceeded: file needs at least {required} bytes, \
                 limit is {limit} bytes; raise --preload-max-bytes or drop --preload"
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Error::Io(err)
    }
}

impl From<FormatError> for Error {
    fn from(err: FormatError) -> Self {
        Error::Format(err)
    }
}

impl Error {
    /// Map to the CLI's `io::Error` convention: malformed input and preload
    /// cap violations are `InvalidInput` (exit code 2); I/O failures keep
    /// their original kind (exit code 1).
    pub fn into_io(self) -> io::Error {
        match self {
            Error::Io(e) => e,
            other => io::Error::new(io::ErrorKind::InvalidInput, other.to_string()),
        }
    }
}

/// One captured record. `data` holds exactly `incl_len` bytes; truncated
/// frames (`incl_len < orig_len`) are kept as-is and never padded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// 1-based record number in the file.
    pub index: u64,
    /// Byte offset of this record's 16-byte header in the file.
    pub offset: u64,
    /// Capture timestamp converted to nanoseconds since the Unix epoch.
    pub timestamp_ns: u64,
    /// Bytes captured for this frame (`data.len()`).
    pub incl_len: u32,
    /// Original frame length on the wire.
    pub orig_len: u32,
    /// Captured bytes, exactly `incl_len` long.
    pub data: Vec<u8>,
}

impl Record {
    /// True when the capture truncated the frame (`incl_len < orig_len`).
    pub fn truncated(&self) -> bool {
        self.incl_len < self.orig_len
    }
}

/// Read at most `buf.len()` bytes, treating a clean end of stream as a
/// short read. `offset` tracks the total bytes consumed from the stream.
fn read_up_to<R: Read>(inner: &mut R, buf: &mut [u8], offset: &mut u64) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match inner.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => {
                filled += n;
                *offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn u16_at(bytes: &[u8], offset: usize, order: ByteOrder) -> u16 {
    let raw = [bytes[offset], bytes[offset + 1]];
    match order {
        ByteOrder::Little => u16::from_le_bytes(raw),
        ByteOrder::Big => u16::from_be_bytes(raw),
    }
}

fn u32_at(bytes: &[u8], offset: usize, order: ByteOrder) -> u32 {
    let raw = [
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ];
    match order {
        ByteOrder::Little => u32::from_le_bytes(raw),
        ByteOrder::Big => u32::from_be_bytes(raw),
    }
}

/// Streaming classic pcap reader.
///
/// The 24-byte global header is validated by [`PcapReader::new`]. Each
/// [`PcapReader::next_record`] call reads exactly one 16-byte record header
/// and its `incl_len` payload bytes, so the reader never consumes more than
/// the current record.
pub struct PcapReader<R> {
    inner: R,
    header: PcapHeader,
    offset: u64,
    records: u64,
}

impl<R: Read> PcapReader<R> {
    /// Read and validate the 24-byte global header.
    pub fn new(mut inner: R) -> Result<Self, Error> {
        let mut bytes = [0u8; 24];
        let mut offset = 0u64;
        let got = read_up_to(&mut inner, &mut bytes, &mut offset)?;
        if got < bytes.len() {
            return Err(FormatError::global(format!(
                "truncated global header: expected 24 bytes, got {got}"
            ))
            .into());
        }
        // The magic is a u32 written in the file's byte order, so the same
        // value read big-endian and little-endian identifies all four
        // classic variants (microseconds/nanoseconds x LE/BE).
        let magic_be = u32_at(&bytes, 0, ByteOrder::Big);
        let magic_le = u32_at(&bytes, 0, ByteOrder::Little);
        if magic_be == 0x0a0d_0d0a || magic_le == 0x0a0d_0d0a {
            return Err(FormatError::global(
                "pcapng is not supported; only classic pcap is supported",
            )
            .into());
        }
        let (byte_order, resolution) = if magic_be == 0xa1b2_c3d4 {
            (ByteOrder::Big, Resolution::Micros)
        } else if magic_le == 0xa1b2_c3d4 {
            (ByteOrder::Little, Resolution::Micros)
        } else if magic_be == 0xa1b2_3c4d {
            (ByteOrder::Big, Resolution::Nanos)
        } else if magic_le == 0xa1b2_3c4d {
            (ByteOrder::Little, Resolution::Nanos)
        } else {
            return Err(FormatError::global(format!(
                "bad magic 0x{:08x}; expected classic pcap magic 0xa1b2c3d4 (microseconds) \
                 or 0xa1b23c4d (nanoseconds)",
                u32_at(&bytes, 0, ByteOrder::Big)
            ))
            .into());
        };
        let version_major = u16_at(&bytes, 4, byte_order);
        let version_minor = u16_at(&bytes, 6, byte_order);
        if (version_major, version_minor) != (2, 4) {
            return Err(FormatError::global(format!(
                "unsupported pcap version {version_major}.{version_minor} (expected 2.4)"
            ))
            .into());
        }
        // thiszone (4..8) and sigfigs (8..12) are ignored: timestamps are
        // kept as UTC epoch values, which is what replay compares.
        let snaplen = u32_at(&bytes, 16, byte_order);
        let linktype = u32_at(&bytes, 20, byte_order);
        if linktype != 1 {
            return Err(FormatError::global(format!(
                "unsupported pcap linktype {linktype}; only EN10MB (1) is supported"
            ))
            .into());
        }
        Ok(Self {
            inner,
            header: PcapHeader {
                byte_order,
                resolution,
                version_major,
                version_minor,
                snaplen,
                linktype,
            },
            offset,
            records: 0,
        })
    }

    /// Validated global header.
    pub fn header(&self) -> PcapHeader {
        self.header
    }

    /// Number of complete records returned so far.
    pub fn records_read(&self) -> u64 {
        self.records
    }

    /// Bytes consumed from the underlying stream so far (header included).
    pub fn bytes_read(&self) -> u64 {
        self.offset
    }

    /// Read the next record, or `Ok(None)` at a clean end of stream.
    ///
    /// Every length is validated before its payload is allocated, so a
    /// corrupt record header can never trigger a huge allocation or panic.
    pub fn next_record(&mut self) -> Result<Option<Record>, Error> {
        let index = self.records + 1;
        let offset = self.offset;
        let mut header = [0u8; 16];
        let got = read_up_to(&mut self.inner, &mut header, &mut self.offset)?;
        if got == 0 {
            return Ok(None);
        }
        if got < header.len() {
            return Err(FormatError::at_record(
                index,
                offset,
                format!("truncated record header: expected 16 bytes, got {got}"),
            )
            .into());
        }
        let order = self.header.byte_order;
        let ts_sec = u32_at(&header, 0, order);
        let ts_frac = u32_at(&header, 4, order);
        let incl_len = u32_at(&header, 8, order);
        let orig_len = u32_at(&header, 12, order);
        let fail =
            |message: String| -> Error { FormatError::at_record(index, offset, message).into() };
        if incl_len > orig_len {
            return Err(fail(format!(
                "incl_len {incl_len} exceeds orig_len {orig_len}"
            )));
        }
        if incl_len > MAX_FRAME_LEN {
            return Err(fail(format!(
                "incl_len {incl_len} exceeds maximum frame length {MAX_FRAME_LEN}"
            )));
        }
        if orig_len > MAX_FRAME_LEN {
            return Err(fail(format!(
                "orig_len {orig_len} exceeds maximum frame length {MAX_FRAME_LEN}"
            )));
        }
        if self.header.snaplen != 0 && incl_len > self.header.snaplen {
            return Err(fail(format!(
                "incl_len {incl_len} exceeds snaplen {}",
                self.header.snaplen
            )));
        }
        let payload_offset = self.offset;
        let mut data = vec![0u8; incl_len as usize];
        let got = read_up_to(&mut self.inner, &mut data, &mut self.offset)?;
        if got < data.len() {
            return Err(fail(format!(
                "truncated record payload: expected {incl_len} bytes, got {got} \
                 (payload at offset {payload_offset})"
            )));
        }
        self.records += 1;
        Ok(Some(Record {
            index,
            offset,
            timestamp_ns: timestamp_ns(ts_sec, ts_frac, self.header.resolution),
            incl_len,
            orig_len,
            data,
        }))
    }
}

/// Fully loaded pcap file (`--preload`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preload {
    pub header: PcapHeader,
    pub records: Vec<Record>,
    /// Total pcap stream bytes consumed, including the 24-byte global
    /// header and each 16-byte record header.
    pub bytes: u64,
}

/// Read a whole classic pcap into memory, rejecting files that would exceed
/// `max_bytes`.
///
/// The cap is charged against the total pcap stream bytes (global header +
/// record headers + captured payloads). The check for each record happens
/// after its header is parsed, before the record is added to `records`, so
/// peak memory stays within `max_bytes` plus at most one 64 KiB frame.
pub fn preload<R: Read>(reader: R, max_bytes: u64) -> Result<Preload, Error> {
    let mut reader = PcapReader::new(reader)?;
    let header = reader.header();
    if 24 > max_bytes {
        return Err(Error::PreloadCap {
            limit: max_bytes,
            required: 24,
        });
    }
    let mut records = Vec::new();
    while let Some(record) = reader.next_record()? {
        let required = record.offset + 16 + u64::from(record.incl_len);
        if required > max_bytes {
            return Err(Error::PreloadCap {
                limit: max_bytes,
                required,
            });
        }
        records.push(record);
    }
    let bytes = reader.bytes_read();
    Ok(Preload {
        header,
        records,
        bytes,
    })
}

/// Classification of one captured frame, driven by the shared frame parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameClass {
    /// Parseable IP frame; the tuple is informational for replay.
    Ip(Tuple),
    /// Non-IP or unparseable frame; the static string is the reason used
    /// by skip statistics. Sent raw only when `--send-non-ip` is set.
    NonIp(&'static str),
}

/// Classify a frame with the same parser the generator uses.
pub fn classify(frame: &[u8]) -> FrameClass {
    match frame::parse(frame) {
        Ok(tuple) => FrameClass::Ip(tuple),
        Err(reason) => FrameClass::NonIp(reason),
    }
}

const MAX_SPEED_TERM: u64 = 1_000_000;

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let rest = a % b;
        a = b;
        b = rest;
    }
    a
}

/// Exact rational replay speed `num / den`: the original inter-frame
/// interval is multiplied by `den / num`.
///
/// Parsed from a plain decimal (`0.5`, `1`, `2.5`, `10`); no floating
/// point is involved in scheduling. Both terms are kept at most
/// `1_000_000`, which bounds the speed to `[0.000001, 1_000_000]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Speed {
    num: u64,
    den: u64,
}

impl Speed {
    pub const ONE: Self = Self { num: 1, den: 1 };

    /// Build a speed from a numerator and denominator (both non-zero),
    /// reduced to lowest terms.
    pub fn new(num: u64, den: u64) -> Result<Self, &'static str> {
        if num == 0 || den == 0 {
            return Err("speed must be positive");
        }
        let divisor = gcd(num.into(), den.into());
        let num = (u128::from(num) / divisor) as u64;
        let den = (u128::from(den) / divisor) as u64;
        if num > MAX_SPEED_TERM || den > MAX_SPEED_TERM {
            return Err("speed out of range (0.000001..=1000000)");
        }
        Ok(Self { num, den })
    }

    /// Numerator of the speed factor.
    pub fn num(self) -> u64 {
        self.num
    }

    /// Denominator of the speed factor.
    pub fn den(self) -> u64 {
        self.den
    }

    /// Scale an original interval in nanoseconds: `round(delta * den / num)`.
    /// Ties round up and the result saturates at `u64::MAX`.
    pub fn scale_ns(self, delta_ns: u64) -> u64 {
        let divisor = u128::from(self.num);
        let scaled = u128::from(delta_ns) * u128::from(self.den);
        ((scaled + divisor / 2) / divisor).min(u128::from(u64::MAX)) as u64
    }

    /// Approximate value for display (stats output only; never scheduling).
    pub fn as_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }
}

impl FromStr for Speed {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let (int_part, frac_part) = match text.split_once('.') {
            Some((int_part, frac_part)) => {
                if frac_part.is_empty() {
                    return Err("invalid speed: expected a decimal number like 0.5");
                }
                (int_part, frac_part)
            }
            None => (text, ""),
        };
        if int_part.is_empty()
            || int_part.len() > 18
            || frac_part.len() > 18
            || !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("invalid speed: expected a decimal number like 0.5");
        }
        let mut num: u128 = 0;
        let mut den: u128 = 1;
        for digit in int_part.bytes().chain(frac_part.bytes()) {
            num = num * 10 + u128::from(digit - b'0');
        }
        for _ in 0..frac_part.len() {
            den *= 10;
        }
        let divisor = gcd(num, den);
        let num = num / divisor;
        let den = den / divisor;
        if num == 0 {
            return Err("speed must be positive");
        }
        if num > u128::from(MAX_SPEED_TERM) || den > u128::from(MAX_SPEED_TERM) {
            return Err("speed out of range (0.000001..=1000000)");
        }
        Ok(Self {
            num: num as u64,
            den: den as u64,
        })
    }
}

/// Replay pacing mode. `--speed` and `--rate` are mutually exclusive at
/// the CLI; this type is the single scheduling view of the chosen mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pace {
    mode: PaceMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaceMode {
    Speed(Speed),
    Rate(u64),
}

impl Pace {
    /// Scale the original inter-frame intervals by an exact rational speed.
    pub const fn speed(speed: Speed) -> Self {
        Self {
            mode: PaceMode::Speed(speed),
        }
    }

    /// Schedule uniformly at `rate` frames per second (1..=1_000_000).
    pub fn rate(rate: u64) -> Result<Self, &'static str> {
        if !(1..=crate::scenario::MAX_RATE).contains(&rate) {
            return Err("rate must be within 1..=1000000 pps");
        }
        Ok(Self {
            mode: PaceMode::Rate(rate),
        })
    }

    /// Speed factor when pacing from original timestamps.
    pub fn speed_factor(self) -> Option<Speed> {
        match self.mode {
            PaceMode::Speed(speed) => Some(speed),
            PaceMode::Rate(_) => None,
        }
    }

    /// Target rate in frames per second when pacing uniformly.
    pub fn rate_pps(self) -> Option<u64> {
        match self.mode {
            PaceMode::Rate(rate) => Some(rate),
            PaceMode::Speed(_) => None,
        }
    }
}

/// Uniform `--rate` deadline for the 0-based emitted frame `index`, in
/// nanoseconds from the replay start: `round(index * 1e9 / rate)`.
pub fn rate_deadline_ns(index: u64, rate: u64) -> u64 {
    if rate == 0 {
        // `Pace::rate` rejects zero; keep this total for direct callers.
        return u64::MAX;
    }
    let divisor = u128::from(rate);
    let scaled = u128::from(index) * 1_000_000_000u128;
    ((scaled + divisor / 2) / divisor).min(u128::from(u64::MAX)) as u64
}

/// Pure deadline state machine for one or more loops of a trace.
///
/// Frames are fed in file order. In speed mode the first record of each
/// loop establishes the time base (via [`Timeline::deadline`] or
/// [`Timeline::observe_skipped`]); in rate mode only emitted frames
/// advance the schedule and skipped frames consume no rate slot.
/// Deadlines are always non-decreasing: an out-of-order timestamp is
/// clamped to the previous deadline and therefore sent immediately.
#[derive(Debug, Clone)]
pub struct Timeline {
    pace: Pace,
    loop_base_ns: u64,
    first_ts_ns: Option<u64>,
    last_deadline_ns: u64,
    emitted: u64,
}

impl Timeline {
    /// Start at the beginning of the first loop, at deadline zero.
    pub fn new(pace: Pace) -> Self {
        Self {
            pace,
            loop_base_ns: 0,
            first_ts_ns: None,
            last_deadline_ns: 0,
            emitted: 0,
        }
    }

    pub fn pace(&self) -> Pace {
        self.pace
    }

    /// Register the timestamp of a record that will not be emitted (a
    /// skipped non-IP frame). In speed mode this still establishes the
    /// time base when it is the first record of a loop; in rate mode a
    /// skipped record does not consume a rate slot.
    pub fn observe_skipped(&mut self, timestamp_ns: u64) {
        if matches!(self.pace.mode, PaceMode::Speed(_)) && self.first_ts_ns.is_none() {
            self.first_ts_ns = Some(timestamp_ns);
        }
    }

    /// Convert the next emitted record's timestamp (ns) into an absolute
    /// deadline in nanoseconds from the replay start.
    pub fn deadline(&mut self, timestamp_ns: u64) -> u64 {
        let raw = match self.pace.mode {
            PaceMode::Speed(speed) => {
                let base_ts = *self.first_ts_ns.get_or_insert(timestamp_ns);
                let delta = timestamp_ns.saturating_sub(base_ts);
                self.loop_base_ns.saturating_add(speed.scale_ns(delta))
            }
            PaceMode::Rate(rate) => rate_deadline_ns(self.emitted, rate),
        };
        let deadline = raw.max(self.last_deadline_ns);
        self.last_deadline_ns = deadline;
        self.emitted += 1;
        deadline
    }

    /// Return to the top of the file for the next loop.
    ///
    /// In speed mode the next loop's first emitted frame is due at the
    /// previous loop's last deadline (the time base is rebuilt, so the
    /// last-frame -> first-frame-of-next-loop gap is zero and the trace is
    /// periodic with its own duration). In rate mode the uniform spacing
    /// continues with the global frame index.
    pub fn next_loop(&mut self) {
        self.loop_base_ns = self.last_deadline_ns;
        self.first_ts_ns = None;
    }

    /// Total emitted frames across all loops.
    pub fn emitted_frames(&self) -> u64 {
        self.emitted
    }

    /// Deadline of the most recently emitted frame.
    pub fn last_deadline_ns(&self) -> u64 {
        self.last_deadline_ns
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, io::Cursor, rc::Rc};

    use super::*;

    fn put_u16(out: &mut Vec<u8>, value: u16, order: ByteOrder) {
        out.extend(match order {
            ByteOrder::Little => value.to_le_bytes(),
            ByteOrder::Big => value.to_be_bytes(),
        });
    }

    fn put_u32(out: &mut Vec<u8>, value: u32, order: ByteOrder) {
        out.extend(match order {
            ByteOrder::Little => value.to_le_bytes(),
            ByteOrder::Big => value.to_be_bytes(),
        });
    }

    fn global(order: ByteOrder, resolution: Resolution, snaplen: u32, linktype: u32) -> Vec<u8> {
        let magic: u32 = match resolution {
            Resolution::Micros => 0xa1b2_c3d4,
            Resolution::Nanos => 0xa1b2_3c4d,
        };
        let mut out = Vec::new();
        put_u32(&mut out, magic, order);
        put_u16(&mut out, 2, order);
        put_u16(&mut out, 4, order);
        put_u32(&mut out, 0, order); // thiszone
        put_u32(&mut out, 0, order); // sigfigs
        put_u32(&mut out, snaplen, order);
        put_u32(&mut out, linktype, order);
        out
    }

    fn record_header(order: ByteOrder, sec: u32, frac: u32, incl: u32, orig: u32) -> Vec<u8> {
        let mut out = Vec::new();
        put_u32(&mut out, sec, order);
        put_u32(&mut out, frac, order);
        put_u32(&mut out, incl, order);
        put_u32(&mut out, orig, order);
        out
    }

    fn push_record(
        out: &mut Vec<u8>,
        order: ByteOrder,
        sec: u32,
        frac: u32,
        orig: u32,
        data: &[u8],
    ) {
        out.extend(record_header(order, sec, frac, data.len() as u32, orig));
        out.extend(data);
    }

    fn ipv4_frame(protocol: u8, payload_len: usize) -> Vec<u8> {
        let tuple = Tuple {
            src: "10.0.0.1".parse().unwrap(),
            dst: "10.0.0.2".parse().unwrap(),
            sport: 1234,
            dport: 80,
            protocol,
        };
        let eth = frame::Ethernet {
            src: [2, 0, 0, 0, 0, 1],
            dst: [2, 0, 0, 0, 0, 2],
            vlan: 0,
            outer_vlan: 0,
        };
        frame::build(eth, tuple, &vec![0xab; payload_len]).unwrap()
    }

    fn ipv6_udp_frame() -> Vec<u8> {
        let tuple = Tuple {
            src: "fd00::1".parse().unwrap(),
            dst: "fd00::2".parse().unwrap(),
            sport: 1234,
            dport: 80,
            protocol: 17,
        };
        let eth = frame::Ethernet {
            src: [2, 0, 0, 0, 0, 1],
            dst: [2, 0, 0, 0, 0, 2],
            vlan: 0,
            outer_vlan: 0,
        };
        frame::build(eth, tuple, &[0xab, 0xcd]).unwrap()
    }

    /// ARP request: Ethernet II with EtherType 0x0806.
    fn non_ip_frame() -> Vec<u8> {
        let mut frame = vec![0xff; 6];
        frame.extend([2, 0, 0, 0, 0, 1]);
        frame.extend([0x08, 0x06]);
        frame.extend([0u8; 28]);
        frame
    }

    /// Reader that exposes how many bytes the parser has consumed.
    struct Counting<'a> {
        data: &'a [u8],
        pos: Rc<Cell<usize>>,
    }

    impl Read for Counting<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.data.len());
            if n == 0 {
                return Ok(0);
            }
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            self.pos.set(self.pos.get() + n);
            Ok(n)
        }
    }

    /// Reader that yields at most one byte per call.
    struct OneByte<'a>(&'a [u8]);

    impl Read for OneByte<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() || self.0.is_empty() {
                return Ok(0);
            }
            buf[0] = self.0[0];
            self.0 = &self.0[1..];
            Ok(1)
        }
    }

    fn read_records<R: Read>(reader: R) -> Result<Vec<Record>, Error> {
        let mut reader = PcapReader::new(reader)?;
        let mut records = Vec::new();
        while let Some(record) = reader.next_record()? {
            records.push(record);
        }
        Ok(records)
    }

    fn format_error<T>(result: Result<T, Error>) -> FormatError {
        match result {
            Err(Error::Format(err)) => err,
            Err(other) => panic!("expected a format error, got {other}"),
            Ok(_) => panic!("expected a format error, got success"),
        }
    }

    #[test]
    fn gt07_all_magics_byte_orders_and_resolutions() {
        let frame = ipv4_frame(17, 2);
        for (order, resolution) in [
            (ByteOrder::Little, Resolution::Micros),
            (ByteOrder::Big, Resolution::Micros),
            (ByteOrder::Little, Resolution::Nanos),
            (ByteOrder::Big, Resolution::Nanos),
        ] {
            let mut bytes = global(order, resolution, 262_144, 1);
            push_record(
                &mut bytes,
                order,
                1_700_000_000,
                123_456,
                frame.len() as u32,
                &frame,
            );
            let mut reader = PcapReader::new(&bytes[..]).unwrap();
            let header = reader.header();
            assert_eq!(header.byte_order, order);
            assert_eq!(header.resolution, resolution);
            assert_eq!((header.version_major, header.version_minor), (2, 4));
            assert_eq!(header.snaplen, 262_144);
            assert_eq!(header.linktype, 1);
            let record = reader.next_record().unwrap().unwrap();
            assert_eq!(record.index, 1);
            assert_eq!(record.offset, 24);
            assert_eq!(record.incl_len, frame.len() as u32);
            assert_eq!(record.orig_len, frame.len() as u32);
            assert_eq!(record.data, frame);
            let expected_ns = match resolution {
                Resolution::Micros => 1_700_000_000_123_456_000,
                Resolution::Nanos => 1_700_000_000_000_123_456,
            };
            assert_eq!(record.timestamp_ns, expected_ns);
            assert!(!record.truncated());
            assert!(matches!(classify(&record.data), FrameClass::Ip(_)));
            assert!(reader.next_record().unwrap().is_none());
        }
    }

    #[test]
    fn gt07_timestamp_resolution_conversion() {
        assert_eq!(
            timestamp_ns(1_700_000_000, 123_456, Resolution::Micros),
            1_700_000_000_123_456_000
        );
        assert_eq!(
            timestamp_ns(1_700_000_000, 123_456, Resolution::Nanos),
            1_700_000_000_000_123_456
        );
        assert_eq!(timestamp_ns(0, 999_999, Resolution::Micros), 999_999_000);
        assert_eq!(timestamp_ns(0, 999_999_999, Resolution::Nanos), 999_999_999);
        assert_eq!(
            timestamp_ns(u32::MAX, 999_999, Resolution::Micros),
            4_294_967_295_999_999_000
        );
        assert_eq!(
            timestamp_ns(u32::MAX, 999_999_999, Resolution::Nanos),
            4_294_967_295_999_999_999
        );
    }

    #[test]
    fn gt07_rejects_bad_global_header() {
        let frame = ipv4_frame(17, 2);
        let good = {
            let mut bytes = global(ByteOrder::Little, Resolution::Micros, 65_535, 1);
            push_record(
                &mut bytes,
                ByteOrder::Little,
                0,
                0,
                frame.len() as u32,
                &frame,
            );
            bytes
        };

        // Bad magic.
        let mut bytes = good.clone();
        bytes[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, None);
        assert_eq!(err.offset, 0);
        assert!(err.message.contains("bad magic"), "{}", err.message);
        assert!(err.to_string().starts_with("pcap: "));
        assert_eq!(
            Error::Format(err).into_io().kind(),
            io::ErrorKind::InvalidInput
        );

        // pcapng SHB magic is called out explicitly.
        let mut pcapng = vec![0x0a, 0x0d, 0x0d, 0x0a];
        pcapng.extend([0u8; 20]);
        let err = format_error(read_records(&pcapng[..]));
        assert!(err.message.contains("pcapng"), "{}", err.message);
        assert!(!err.message.contains("bad magic"), "{}", err.message);

        // Truncated or empty global header.
        for len in [0usize, 1, 12, 23] {
            let err = format_error(read_records(&good[..len]));
            assert_eq!(err.record, None);
            assert_eq!(err.offset, 0);
            assert!(
                err.message.contains("truncated global header"),
                "{}",
                err.message
            );
            assert!(
                err.message.contains(&format!("got {len}")),
                "{}",
                err.message
            );
        }

        // Unsupported version.
        let mut bytes = good.clone();
        bytes[6..8].copy_from_slice(&3u16.to_le_bytes());
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, None);
        assert_eq!(err.offset, 0);
        assert!(
            err.message.contains("unsupported pcap version 2.3"),
            "{}",
            err.message
        );

        // Unsupported link type.
        let bytes = global(ByteOrder::Little, Resolution::Micros, 65_535, 101);
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, None);
        assert_eq!(err.offset, 0);
        assert!(
            err.message.contains("unsupported pcap linktype 101"),
            "{}",
            err.message
        );
        assert!(err.message.contains("EN10MB"), "{}", err.message);
    }

    #[test]
    fn gt07_rejects_bad_record_headers_and_lengths() {
        let frame = ipv4_frame(17, 2);
        let global_bytes = global(ByteOrder::Little, Resolution::Micros, 65_535, 1);
        let rec_len = 16 + frame.len() as u64;
        let first_offset = 24u64;
        let second_offset = 24 + rec_len;

        // Truncated record header: 8 of 16 bytes.
        let mut bytes = global_bytes.clone();
        bytes.extend(
            &record_header(
                ByteOrder::Little,
                0,
                0,
                frame.len() as u32,
                frame.len() as u32,
            )[..8],
        );
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, Some(1));
        assert_eq!(err.offset, first_offset);
        assert!(
            err.message.contains("truncated record header"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("expected 16 bytes, got 8"),
            "{}",
            err.message
        );

        // Trailing garbage after one good record is a truncated second header.
        let mut bytes = global_bytes.clone();
        push_record(
            &mut bytes,
            ByteOrder::Little,
            0,
            0,
            frame.len() as u32,
            &frame,
        );
        bytes.extend([1, 2, 3]);
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, Some(2));
        assert_eq!(err.offset, second_offset);
        assert!(
            err.message.contains("truncated record header"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("expected 16 bytes, got 3"),
            "{}",
            err.message
        );

        // Truncated payload on the second record.
        let mut bytes = global_bytes.clone();
        push_record(
            &mut bytes,
            ByteOrder::Little,
            0,
            0,
            frame.len() as u32,
            &frame,
        );
        let claim = 100u32;
        bytes.extend(record_header(ByteOrder::Little, 1, 0, claim, claim));
        bytes.extend(&frame[..10]);
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, Some(2));
        assert_eq!(err.offset, second_offset);
        assert!(
            err.message.contains("truncated record payload"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("expected 100 bytes, got 10"),
            "{}",
            err.message
        );
        assert!(
            err.message
                .contains(&format!("payload at offset {}", second_offset + 16)),
            "{}",
            err.message
        );

        // incl_len > orig_len.
        let mut bytes = global_bytes.clone();
        bytes.extend(record_header(ByteOrder::Little, 0, 0, 60, 50));
        bytes.extend([0u8; 60]);
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, Some(1));
        assert_eq!(err.offset, first_offset);
        assert!(
            err.message.contains("incl_len 60 exceeds orig_len 50"),
            "{}",
            err.message
        );

        // Absurd incl_len must be rejected from the header alone, without
        // allocating or waiting for payload bytes.
        let mut bytes = global_bytes.clone();
        bytes.extend(record_header(ByteOrder::Little, 0, 0, u32::MAX, u32::MAX));
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, Some(1));
        assert_eq!(err.offset, first_offset);
        assert!(
            err.message.contains("exceeds maximum frame length 65535"),
            "{}",
            err.message
        );

        // Absurd orig_len with a small incl_len.
        let mut bytes = global_bytes.clone();
        bytes.extend(record_header(ByteOrder::Little, 0, 0, 60, 70_000));
        bytes.extend([0u8; 60]);
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, Some(1));
        assert!(
            err.message
                .contains("orig_len 70000 exceeds maximum frame length 65535"),
            "{}",
            err.message
        );

        // incl_len above the global snaplen.
        let mut bytes = global(ByteOrder::Little, Resolution::Micros, 40, 1);
        bytes.extend(record_header(ByteOrder::Little, 0, 0, 60, 60));
        bytes.extend([0u8; 60]);
        let err = format_error(read_records(&bytes[..]));
        assert_eq!(err.record, Some(1));
        assert_eq!(err.offset, first_offset);
        assert!(
            err.message.contains("incl_len 60 exceeds snaplen 40"),
            "{}",
            err.message
        );
    }

    #[test]
    fn gt07_truncated_frames_are_kept_as_is() {
        let full = ipv4_frame(17, 100);
        let cut = 100usize;
        assert!(cut < full.len());
        let mut bytes = global(ByteOrder::Little, Resolution::Micros, 262_144, 1);
        push_record(
            &mut bytes,
            ByteOrder::Little,
            0,
            0,
            full.len() as u32,
            &full[..cut],
        );
        push_record(&mut bytes, ByteOrder::Little, 0, 0, 0, &[]);
        let records = read_records(&bytes[..]).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].incl_len, cut as u32);
        assert_eq!(records[0].orig_len, full.len() as u32);
        assert_eq!(records[0].data.len(), cut);
        assert_eq!(records[0].data, full[..cut]);
        assert!(records[0].truncated());
        assert!(matches!(classify(&records[0].data), FrameClass::Ip(_)));
        assert_eq!(records[1].data.len(), 0);
        assert_eq!(records[1].incl_len, 0);
        assert_eq!(records[1].orig_len, 0);
        assert!(!records[1].truncated());
        assert_eq!(
            classify(&records[1].data),
            FrameClass::NonIp("short Ethernet")
        );
    }

    #[test]
    fn gt07_valid_fixture_counts_match_file() {
        let udp = ipv4_frame(17, 2);
        let tcp = ipv4_frame(6, 2);
        let arp = non_ip_frame();
        let v6 = ipv6_udp_frame();
        let long = ipv4_frame(17, 100);
        let cut = 100usize;
        let mut bytes = global(ByteOrder::Little, Resolution::Micros, 262_144, 1);
        {
            let mut push = |sec: u32, frac: u32, orig: u32, data: &[u8]| {
                push_record(&mut bytes, ByteOrder::Little, sec, frac, orig, data);
            };
            push(10, 0, udp.len() as u32, &udp);
            push(10, 500_000, tcp.len() as u32, &tcp);
            push(10, 600_000, arp.len() as u32, &arp);
            push(10, 700_000, v6.len() as u32, &v6);
            push(11, 0, long.len() as u32, &long[..cut]);
        }
        let records = read_records(&bytes[..]).unwrap();
        assert_eq!(records.len(), 5);
        assert_eq!(
            records.iter().map(|r| r.index).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        let (mut ip, mut non_ip, mut truncated) = (0u64, 0u64, 0u64);
        for record in &records {
            if record.truncated() {
                truncated += 1;
            }
            match classify(&record.data) {
                FrameClass::Ip(_) => ip += 1,
                FrameClass::NonIp(reason) => {
                    assert_eq!(reason, "unsupported or truncated IP header");
                    non_ip += 1;
                }
            }
        }
        // Default replay skips non-IP frames: 4 sent, 1 skipped.
        assert_eq!((ip, non_ip, truncated), (4, 1, 1));
        // --send-non-ip forwards the ARP frame too: all 5 records are sent.
        assert_eq!(ip + non_ip, 5);
        // Timestamps and offsets follow the file.
        assert_eq!(records[0].timestamp_ns, 10_000_000_000);
        assert_eq!(records[1].timestamp_ns, 10_500_000_000);
        assert_eq!(records[2].timestamp_ns, 10_600_000_000);
        assert_eq!(records[3].timestamp_ns, 10_700_000_000);
        assert_eq!(records[4].timestamp_ns, 11_000_000_000);
        let mut offset = 24u64;
        for record in &records {
            assert_eq!(record.offset, offset);
            offset += 16 + u64::from(record.incl_len);
        }
        assert_eq!(offset, bytes.len() as u64);
    }

    #[test]
    fn gt07_streams_without_reading_ahead_and_handles_short_reads() {
        let frame = ipv4_frame(17, 2);
        let mut bytes = global(ByteOrder::Big, Resolution::Nanos, 65_535, 1);
        push_record(&mut bytes, ByteOrder::Big, 1, 2, frame.len() as u32, &frame);
        push_record(&mut bytes, ByteOrder::Big, 3, 4, frame.len() as u32, &frame);

        // The parser consumes exactly the header/record bytes it asks for;
        // it does not buffer the rest of the file up front.
        let consumed = Rc::new(Cell::new(0usize));
        let mut reader = PcapReader::new(Counting {
            data: &bytes,
            pos: consumed.clone(),
        })
        .unwrap();
        assert_eq!(consumed.get(), 24);
        let first = reader.next_record().unwrap().unwrap();
        assert_eq!(first.index, 1);
        assert_eq!(consumed.get(), 24 + 16 + frame.len());
        let second = reader.next_record().unwrap().unwrap();
        assert_eq!(second.index, 2);
        assert_eq!(consumed.get(), bytes.len());
        assert!(reader.next_record().unwrap().is_none());
        assert_eq!(reader.records_read(), 2);

        // A reader that yields one byte per call drives the same parser.
        let records = read_records(OneByte(&bytes)).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].data, frame);
        assert_eq!(records[1].data, frame);
        assert_eq!(records[0].timestamp_ns, 1_000_000_002);
        assert_eq!(records[1].timestamp_ns, 3_000_000_004);
        assert_eq!(records[0].offset, 24);
        assert_eq!(records[1].offset, 24 + 16 + frame.len() as u64);

        // A plain Cursor works too, and reports the final position.
        let mut cursor = Cursor::new(bytes.as_slice());
        let records = read_records(&mut cursor).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(cursor.position(), bytes.len() as u64);
    }

    #[test]
    fn gt07_preload_enforces_memory_cap() {
        assert_eq!(DEFAULT_PRELOAD_MAX_BYTES, 64 * 1024 * 1024);
        let frame = ipv4_frame(17, 2);
        let mut bytes = global(ByteOrder::Little, Resolution::Micros, 65_535, 1);
        push_record(
            &mut bytes,
            ByteOrder::Little,
            0,
            0,
            frame.len() as u32,
            &frame,
        );
        push_record(
            &mut bytes,
            ByteOrder::Little,
            1,
            0,
            frame.len() as u32,
            &frame,
        );
        let total = bytes.len() as u64;

        // A cap exactly equal to the file succeeds.
        let loaded = preload(&bytes[..], total).unwrap();
        assert_eq!(loaded.header.linktype, 1);
        assert_eq!(loaded.records.len(), 2);
        assert_eq!(loaded.bytes, total);
        assert_eq!(loaded.records[0].data, frame);
        assert_eq!(loaded.records[0].index, 1);
        assert_eq!(loaded.records[1].index, 2);

        // A cap below the 24-byte global header is rejected up front.
        match preload(&bytes[..], 23).unwrap_err() {
            Error::PreloadCap { limit, required } => {
                assert_eq!(limit, 23);
                assert_eq!(required, 24);
            }
            other => panic!("unexpected error: {other}"),
        }

        // A cap that fits only the header plus the first record rejects the
        // second record.
        let first_end = 24 + 16 + frame.len() as u64;
        match preload(&bytes[..], first_end).unwrap_err() {
            Error::PreloadCap { limit, required } => {
                assert_eq!(limit, first_end);
                assert_eq!(required, total);
            }
            other => panic!("unexpected error: {other}"),
        }

        // The error is reported as invalid input for the CLI.
        let err = preload(&bytes[..], first_end).unwrap_err();
        assert!(err.to_string().contains("preload memory cap"), "{err}");
        assert_eq!(err.into_io().kind(), io::ErrorKind::InvalidInput);
        // A one-byte-short cap is rejected too.
        assert!(matches!(
            preload(&bytes[..], total - 1),
            Err(Error::PreloadCap { .. })
        ));
    }

    #[test]
    fn gt08_speed_table() {
        let cases: &[(&str, &[u64], &[u64])] = &[
            (
                "0.5",
                &[1_000_000_000, 1_002_000_000, 1_004_000_000],
                &[0, 4_000_000, 8_000_000],
            ),
            (
                "1",
                &[
                    1_700_000_000_000_000,
                    1_700_000_000_250_000,
                    1_700_000_000_500_000,
                    1_700_000_000_750_000,
                ],
                &[0, 250_000, 500_000, 750_000],
            ),
            ("2", &[0, 1_000_000, 5_000_000], &[0, 500_000, 2_500_000]),
            ("3", &[0, 3_000_000, 9_000_000], &[0, 1_000_000, 3_000_000]),
            (
                "10",
                &[10_000_000, 20_000_000, 25_000_000],
                &[0, 1_000_000, 1_500_000],
            ),
            ("2.5", &[0, 10_000_000], &[0, 4_000_000]),
            ("0.5", &[0, 3_600_000_000_000], &[0, 7_200_000_000_000]),
            ("2", &[0, 86_400_000_000_000], &[0, 43_200_000_000_000]),
            (
                "0.5",
                &[0, 4_294_967_295_999_999_000],
                &[0, 8_589_934_591_999_998_000],
            ),
            // Single-frame traces: the first frame is the baseline at zero.
            ("1", &[123], &[0]),
            ("10", &[123], &[0]),
        ];
        for (speed, timestamps, expected) in cases {
            let speed: Speed = speed.parse().unwrap();
            let mut timeline = Timeline::new(Pace::speed(speed));
            let actual: Vec<u64> = timestamps.iter().map(|&ts| timeline.deadline(ts)).collect();
            assert_eq!(actual.as_slice(), *expected, "speed {speed:?}");
            assert_eq!(actual[0], 0, "first frame is the baseline");
            assert_eq!(timeline.emitted_frames(), expected.len() as u64);
        }
        // Zero frames emit no deadlines at all.
        let timeline = Timeline::new(Pace::speed(Speed::ONE));
        assert_eq!(timeline.emitted_frames(), 0);
        assert_eq!(timeline.last_deadline_ns(), 0);
    }

    #[test]
    fn gt08_rate_table() {
        let cases: &[(u64, usize, &[u64])] = &[
            (1, 4, &[0, 1_000_000_000, 2_000_000_000, 3_000_000_000]),
            (1000, 4, &[0, 1_000_000, 2_000_000, 3_000_000]),
            (100_000, 4, &[0, 10_000, 20_000, 30_000]),
            (3, 4, &[0, 333_333_333, 666_666_667, 1_000_000_000]),
            (7, 4, &[0, 142_857_143, 285_714_286, 428_571_429]),
            (1_000_000, 3, &[0, 1_000, 2_000]),
        ];
        for &(rate, count, expected) in cases {
            let mut timeline = Timeline::new(Pace::rate(rate).unwrap());
            // Original timestamps are ignored in rate mode.
            let actual: Vec<u64> = (0..count)
                .map(|i| timeline.deadline(i as u64 * 7_777))
                .collect();
            assert_eq!(actual.as_slice(), expected, "rate {rate}");
            assert_eq!(timeline.emitted_frames(), count as u64);
        }
        // Boundary: one frame is due at zero; zero frames produce nothing.
        let mut timeline = Timeline::new(Pace::rate(1000).unwrap());
        assert_eq!(timeline.deadline(999), 0);
        assert_eq!(timeline.emitted_frames(), 1);
        let timeline = Timeline::new(Pace::rate(1000).unwrap());
        assert_eq!(timeline.emitted_frames(), 0);
        // Rate validation.
        assert!(Pace::rate(0).is_err());
        assert!(Pace::rate(crate::scenario::MAX_RATE).is_ok());
        assert!(Pace::rate(crate::scenario::MAX_RATE + 1).is_err());
        assert_eq!(Pace::rate(1000).unwrap().rate_pps(), Some(1000));
        assert_eq!(Pace::rate(1000).unwrap().speed_factor(), None);
        assert_eq!(Pace::speed(Speed::ONE).speed_factor(), Some(Speed::ONE));
        assert_eq!(Pace::speed(Speed::ONE).rate_pps(), None);
    }

    #[test]
    fn gt08_rounding_is_cumulative_without_drift() {
        let base = 1_000_000_000;
        // Conversion uses the difference from the time base, not the sum of
        // individually rounded intervals.
        let mut timeline = Timeline::new(Pace::speed("3".parse().unwrap()));
        let deadlines: Vec<u64> = (0..=4).map(|i| timeline.deadline(base + i)).collect();
        assert_eq!(deadlines, vec![0, 0, 1, 1, 1]);
        // The four 1 ns intervals total 4 ns -> round(4/3) = 1 ns; summing
        // per-interval floors would have yielded 0 ns.
        assert_eq!(*deadlines.last().unwrap(), 1);

        let three: Speed = "3".parse().unwrap();
        assert_eq!(three.scale_ns(0), 0);
        assert_eq!(three.scale_ns(1), 0);
        assert_eq!(three.scale_ns(2), 1);
        assert_eq!(three.scale_ns(3), 1);
        assert_eq!(three.scale_ns(4), 1);
        assert_eq!(three.scale_ns(5), 2);
        let half: Speed = "0.5".parse().unwrap();
        assert_eq!((half.num(), half.den()), (1, 2));
        assert_eq!(half.scale_ns(3), 6);
        let two: Speed = "2".parse().unwrap();
        assert_eq!((two.num(), two.den()), (2, 1));
        assert_eq!(two.scale_ns(3), 2); // 1.5 ns rounds up
        // Saturation for extreme scaling instead of wrapping.
        let slow = Speed::new(1, 1_000_000).unwrap();
        assert_eq!(slow.scale_ns(u64::MAX), u64::MAX);
        // Rate deadlines saturate too instead of overflowing.
        assert_eq!(rate_deadline_ns(u64::MAX, 1), u64::MAX);
        assert_eq!(rate_deadline_ns(0, 7), 0);
        assert_eq!(rate_deadline_ns(1, 1), 1_000_000_000);
    }

    #[test]
    fn gt08_out_of_order_and_skipped_records() {
        let base = 1_700_000_000_000_000;
        // Out-of-order timestamps are clamped to the previous deadline.
        let mut timeline = Timeline::new(Pace::speed(Speed::ONE));
        let deadlines: Vec<u64> = [0u64, 5_000_000, 3_000_000, 10_000_000]
            .iter()
            .map(|&delta| timeline.deadline(base + delta))
            .collect();
        assert_eq!(deadlines, vec![0, 5_000_000, 5_000_000, 10_000_000]);

        // A skipped first record still establishes the speed-mode time base.
        let mut timeline = Timeline::new(Pace::speed(Speed::ONE));
        timeline.observe_skipped(base);
        assert_eq!(timeline.deadline(base + 2_000_000), 2_000_000);
        assert_eq!(timeline.emitted_frames(), 1);
        timeline.next_loop();
        timeline.observe_skipped(base);
        assert_eq!(timeline.deadline(base + 2_000_000), 4_000_000);

        // In rate mode a skipped record consumes no rate slot.
        let mut timeline = Timeline::new(Pace::rate(1000).unwrap());
        timeline.observe_skipped(base);
        assert_eq!(timeline.deadline(base), 0);
        timeline.observe_skipped(base);
        assert_eq!(timeline.deadline(base + 5), 1_000_000);
    }

    #[test]
    fn gt08_loop_rebases_time_base() {
        let base = 1_700_000_000_000_000;
        let trace = [0u64, 2_000_000, 5_000_000];

        // Speed mode: the next loop starts at the previous loop's last
        // deadline, so the last-frame -> first-frame-of-next-loop gap is
        // zero and the trace repeats with its own duration as the period.
        let mut timeline = Timeline::new(Pace::speed(Speed::ONE));
        let mut deadlines = Vec::new();
        for _ in 0..3 {
            for &delta in &trace {
                deadlines.push(timeline.deadline(base + delta));
            }
            timeline.next_loop();
        }
        assert_eq!(
            deadlines,
            vec![
                0, 2_000_000, 5_000_000, 5_000_000, 7_000_000, 10_000_000, 10_000_000, 12_000_000,
                15_000_000,
            ]
        );
        assert_eq!(timeline.emitted_frames(), 9);

        // Rate mode keeps uniform spacing across loop boundaries.
        let mut timeline = Timeline::new(Pace::rate(1000).unwrap());
        let mut deadlines = Vec::new();
        for _ in 0..2 {
            for &delta in &trace {
                deadlines.push(timeline.deadline(base + delta));
            }
            timeline.next_loop();
        }
        assert_eq!(
            deadlines,
            vec![0, 1_000_000, 2_000_000, 3_000_000, 4_000_000, 5_000_000]
        );

        // One-frame trace: speed mode repeats at the same deadline; rate
        // mode advances one rate interval per loop.
        let mut timeline = Timeline::new(Pace::speed(Speed::ONE));
        let mut single = Vec::new();
        for _ in 0..3 {
            single.push(timeline.deadline(base));
            timeline.next_loop();
        }
        assert_eq!(single, vec![0, 0, 0]);
        let mut timeline = Timeline::new(Pace::rate(1000).unwrap());
        let mut single = Vec::new();
        for _ in 0..3 {
            single.push(timeline.deadline(base));
            timeline.next_loop();
        }
        assert_eq!(single, vec![0, 1_000_000, 2_000_000]);
    }

    #[test]
    fn gt08_speed_parsing() {
        for (text, num, den) in [
            ("0.5", 1, 2),
            ("1", 1, 1),
            ("2", 2, 1),
            ("3", 3, 1),
            ("10", 10, 1),
            ("2.5", 5, 2),
            ("0.25", 1, 4),
            ("0.500", 1, 2),
            ("1000000", 1_000_000, 1),
            ("0.000001", 1, 1_000_000),
            (" 2 ", 2, 1),
        ] {
            let speed: Speed = text.parse().unwrap_or_else(|e| panic!("{text:?}: {e}"));
            assert_eq!((speed.num(), speed.den()), (num, den), "{text:?}");
            assert_eq!(speed.as_f64(), num as f64 / den as f64);
        }
        for text in [
            "",
            "0",
            "0.0",
            "-1",
            "abc",
            "1.2.3",
            "1e3",
            "2.",
            ".5",
            "0.0000001",
            "0.5x",
            "1000001",
        ] {
            assert!(
                text.parse::<Speed>().is_err(),
                "{text:?} should be rejected"
            );
        }
        assert_eq!(Speed::new(2, 4).unwrap(), Speed::new(1, 2).unwrap());
        assert!(Speed::new(0, 1).is_err());
        assert!(Speed::new(1, 0).is_err());
    }
}
