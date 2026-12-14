use super::*;
use crate::{
    observed::HEADER,
    scenario::{Prefix, load},
};

fn row(w: u64, port: u16, n: u64, complete: u8) -> String {
    format!(
        "{w},{},lo,ingress,127.0.0.0/24,127.0.0.2,{port},17,pass,0,{n},{w},{w},0,0,{complete}",
        w + 1000
    )
}
fn verify(rows: &[String], strict: bool, count: u64) -> io::Result<Report> {
    let s = load(include_str!("../examples/local.toml"), Prefix(24, 64), true)?;
    let split = |s: &str| s.split(',').map(String::from).collect();
    let table = CsvTable {
        path: "test".into(),
        header: split(HEADER),
        rows: rows.iter().map(|s| split(s)).collect(),
    };
    compare(
        &s,
        count,
        &table,
        &Options {
            window_ms: 1000,
            strict,
            start_ms: Some(100),
            filter: Filter::default(),
        },
    )
}
#[test]
fn gt09_submillisecond_boundary() {
    let r = row(100, 5300, 1000, 1);
    let timestamp = |ms| r.replace(",100,100,0,0,", &format!(",100,{ms},0,0,"));
    assert_eq!(verify(&[timestamp(1100)], true, 1000).unwrap().code(), 0);
    assert!(verify(&[timestamp(1101)], true, 1000).is_err());
}
#[test]
fn gt09_counts_and_json() {
    let exact = row(100, 5300, 1000, 1);
    let good = verify(std::slice::from_ref(&exact), true, 1000).unwrap();
    assert_eq!(good.code(), 0);
    let mut out = vec![];
    good.write(&mut out, true).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        value["profiles"][0],
        serde_json::json!({"profile":"dns","sent":1000,"expected":1000,"counted":1000,"delta":0})
    );
    let wrong = verify(&[row(100, 5301, 1000, 1)], true, 1000).unwrap();
    assert_eq!(wrong.code(), 3);
    assert_eq!(wrong.differences[0].category, "missing");
    assert_eq!(wrong.differences[1].category, "extra");
    let delta = verify(&[row(100, 5300, 999, 1)], false, 1000).unwrap();
    assert_eq!(delta.differences[0].delta, -1);
    assert_eq!(delta.differences[0].category, "count");
    assert!(verify(&[exact.clone(), exact.clone()], false, 1000).is_err());
    assert!(
        verify(
            &[row(100, 5300, u64::MAX, 1), row(1100, 5300, 1, 1)],
            false,
            1000
        )
        .is_err()
    );
    assert_eq!(verify(&[], false, 1000).unwrap().code(), 3);
}
#[test]
fn gt09_boundaries() {
    let r = verify(&[row(1100, 5300, 1000, 1)], false, 2000).unwrap();
    assert_eq!(r.differences[0].delta, -1000);
    for (w, strict, code) in [(1100, false, 0), (1100, true, 3), (2100, false, 3)] {
        assert_eq!(
            verify(&[row(w, 5300, 1000, 1)], strict, 1000)
                .unwrap()
                .code(),
            code
        );
    }
    let tail = row(1100, 5300, 1, 0);
    assert_eq!(
        verify(&[row(100, 5300, 1000, 1), tail.clone()], true, 2000)
            .unwrap()
            .code(),
        0
    );
    assert_eq!(verify(&[tail], false, 1000).unwrap().code(), 3);
    assert_eq!(
        verify(&[row(1100, 5300, 1000, 1)], false, 2000)
            .unwrap()
            .code(),
        3
    );
    assert_eq!(
        verify(
            &[
                row(100, 5300, 5, 1),
                row(1100, 5300, 1000, 1),
                row(2100, 5300, 995, 1)
            ],
            false,
            2000
        )
        .unwrap()
        .code(),
        0
    );
}
