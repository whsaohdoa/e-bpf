use std::fs;

use traffic::console::{
    pcap_index,
    verification::{VerificationRequest, verify_csv},
};

#[test]
fn verification_reports_difference_and_cleans_input() {
    let scenario = traffic::scenario::load(
        include_str!("../examples/local.toml"),
        traffic::scenario::Prefix(24, 64),
        true,
    )
    .unwrap();
    let root = std::env::temp_dir().join(format!("traffic-evidence-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let request = VerificationRequest {
        iface: Some("lo".into()), window_ms: 1000, start_ms: Some(1000),
        from_ms: None, to_ms: None, strict: true,
        csv: concat!(
            "window_start_ms,window_end_ms,iface,direction,src_prefix,dst_addr,dst_port,protocol,action,rule_id,count,first_seen_ms,last_seen_ms,sample_dropped,degraded,window_complete\n",
            "1000,2000,lo,ingress,127.0.0.0/24,127.0.0.2,5300,17,pass,0,1,1000,1999,0,0,1\n",
        ).into(),
    };
    let (record, code) = verify_csv(&scenario, 2, &request, &root, 1024 * 1024).unwrap();
    assert_eq!(code, 3);
    assert_eq!(record.state, "difference");
    assert!(fs::read_dir(&root).unwrap().next().is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pcap_preview_accepts_classic_header_and_rejects_oversize() {
    let mut bytes = vec![0; 24];
    bytes[0..4].copy_from_slice(&[0xd4, 0xc3, 0xb2, 0xa1]);
    bytes[4..8].copy_from_slice(&[2, 0, 4, 0]);
    bytes[20..24].copy_from_slice(&[1, 0, 0, 0]);
    let preview = pcap_index::preview(&bytes, 100, 1024).unwrap();
    assert_eq!(preview.format, "classic_pcap");
    bytes.resize(2048, 0);
    assert!(pcap_index::preview(&bytes, 100, 1024).is_err());
}
