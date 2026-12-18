use std::io::{self, Cursor};

use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct PcapPreview {
    pub format: String,
    pub records: Vec<IndexEntry>,
    pub truncated: u64,
    pub skipped: u64,
}

#[derive(Debug, Serialize)]
pub struct IndexEntry {
    pub index: u64,
    pub offset: u64,
    pub relative_ns: String,
    pub status: String,
}

pub fn preview(bytes: &[u8], max_records: usize, max_bytes: usize) -> io::Result<PcapPreview> {
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pcap input exceeds limit",
        ));
    }
    let mut reader =
        crate::pcap::PcapReader::new(Cursor::new(bytes)).map_err(crate::pcap::Error::into_io)?;
    let mut records = Vec::new();
    while records.len() < max_records {
        match reader.next_record() {
            Ok(Some(frame)) => records.push(IndexEntry {
                index: records.len() as u64,
                offset: frame.offset,
                relative_ns: frame.timestamp_ns.to_string(),
                status: "record".into(),
            }),
            Ok(None) => break,
            Err(error) => return Err(error.into_io()),
        }
    }
    Ok(PcapPreview {
        format: "classic_pcap".into(),
        records,
        truncated: 0,
        skipped: 0,
    })
}
