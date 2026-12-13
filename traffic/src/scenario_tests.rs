use crate::scenario::*;
const DATA: &str = include_str!("../examples/local.toml");
fn read(s: &str) -> std::io::Result<Scenario> {
    load(s, Prefix(24, 64), true)
}

#[test]
fn gt03_validation() {
    let second = DATA[DATA.find("[[profile]]").unwrap()..]
        .replace("dns", "other")
        .replace("40000-40001", "41000")
        .replace("127.0.0.1", "127.0.0.3");
    let both = format!("{DATA}{second}");
    for s in [
        both.clone(),
        both.replace("weight = 3", "weight = 4294967295"),
        DATA.replace("weight = 3", "weight = 0"),
        include_str!("../examples/invalid.toml").into(),
    ] {
        assert!(read(&s).is_err());
    }
    assert_eq!(
        load(&both, Prefix(24, 64), false).unwrap().warnings.len(),
        1
    );
    let e = read(&DATA.replace("5300", "0")).err().unwrap();
    assert!(e.to_string().starts_with("8:"), "{e}");
}
#[test]
fn gt06_udp() {
    assert!(read(DATA).unwrap().profiles[0].udp().is_ok());
    for s in [
        DATA.replace("127.0.0.1", "192.0.2.1"),
        DATA.replace("127.0.0.2", "192.0.2.2"),
        format!("{DATA}l2 = {{ vlan = 1 }}"),
    ] {
        assert!(read(&s).unwrap().profiles[0].udp().is_err());
    }
}
