use super::*;
use std::collections::HashSet;

fn lines(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("every audit line is one JSON object"))
        .collect()
}

fn file_audit(dir: &tempfile::TempDir) -> (Audit, std::path::PathBuf) {
    let path = dir.path().join("audit.jsonl");
    let audit = Audit::new();
    audit.install(&Destination::File(path.clone())).unwrap();
    (audit, path)
}

#[test]
fn the_catalog_is_closed_and_consistent() {
    assert_eq!(Reason::ALL.len(), Reason::COUNT);
    for (index, reason) in Reason::ALL.iter().enumerate() {
        assert_eq!(*reason as usize, index, "{reason:?} is out of order in ALL");
        assert!((reason.event() as usize) < Event::COUNT);
    }
    let names: HashSet<&str> = Reason::ALL.iter().map(|r| r.as_str()).collect();
    assert_eq!(names.len(), Reason::COUNT, "reason names must be unique");
    for name in names {
        assert!(
            name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
            "{name} is not a plain label value"
        );
    }
    let events: HashSet<&str> = Reason::ALL.iter().map(|r| r.event().as_str()).collect();
    assert_eq!(events.len(), Event::COUNT, "every event has a reason");
}

#[test]
fn events_are_counted_without_a_sink() {
    let audit = Audit::new();
    for _ in 0..3 {
        audit.emit(Reason::Oversize, Fields::default());
    }
    audit.emit(Reason::WsToken, Fields::default());
    assert_eq!(audit.count(Reason::Oversize), 3);
    assert_eq!(audit.count(Reason::WsToken), 1);
    assert_eq!(audit.count(Reason::Replay), 0);
    assert_eq!((audit.suppressed(), audit.dropped()), (0, 0));
    assert!(audit.flush(Duration::from_millis(10)));
}

#[test]
fn a_line_is_one_json_object_with_the_shared_schema() {
    let dir = tempfile::tempdir().unwrap();
    let (audit, path) = file_audit(&dir);
    audit.set_tenant("T_A");
    audit.emit(
        Reason::AcceptPolicy,
        Fields {
            identity: Some("bob"),
            target: Some("alice-w"),
            subject: Some("hub.pub.bob.task.x"),
            channel: Some("task.x"),
            message_id: Some("m-1"),
            ..Default::default()
        },
    );
    audit.emit(
        Reason::WsLagged,
        Fields {
            count: Some(42),
            ..Default::default()
        },
    );
    assert!(audit.flush(Duration::from_secs(5)));
    let lines = lines(&path);
    assert_eq!(lines.len(), 2);
    let first = &lines[0];
    assert_eq!(first["audit"], SCHEMA_VERSION);
    assert_eq!(first["component"], "hub-server");
    assert_eq!(first["event"], "acl_denied");
    assert_eq!(first["reason"], "accept_policy");
    assert_eq!(first["outcome"], "denied");
    assert_eq!(first["tenant"], "T_A");
    assert_eq!(first["identity"], "bob");
    assert_eq!(first["target"], "alice-w");
    assert_eq!(first["message_id"], "m-1");
    assert!(first.get("op").is_none(), "unset fields are left out");
    let ts = first["ts"].as_str().unwrap();
    assert!(ts.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(ts).is_ok());
    assert_eq!(lines[1]["outcome"], "dropped");
    assert_eq!(lines[1]["count"], 42);
    assert_eq!(audit.count(Reason::AcceptPolicy), 1);
}

#[test]
fn a_value_cannot_break_out_of_its_line_and_long_values_are_cut() {
    let dir = tempfile::tempdir().unwrap();
    let (audit, path) = file_audit(&dir);
    let forged = "x\"}\n{\"audit\":1,\"event\":\"forged\"}";
    let long = "é".repeat(5000);
    audit.emit(
        Reason::InvalidRecipient,
        Fields {
            subject: Some(forged),
            identity: Some(&long),
            ..Default::default()
        },
    );
    assert!(audit.flush(Duration::from_secs(5)));
    let raw = std::fs::read_to_string(&path).unwrap();
    assert_eq!(raw.lines().count(), 1);
    let line = &lines(&path)[0];
    assert_eq!(line["event"], "message_dropped");
    assert_eq!(line["subject"], forged);
    assert_eq!(line["identity"].as_str().unwrap().chars().count(), 256);
}

#[test]
fn lines_are_flood_limited_and_every_event_is_still_counted() {
    let dir = tempfile::tempdir().unwrap();
    let (audit, path) = file_audit(&dir);
    for _ in 0..500 {
        audit.emit(Reason::LegacySubject, Fields::default());
    }
    // Another event has its own budget.
    audit.emit(Reason::Registered, Fields::default());
    assert!(audit.flush(Duration::from_secs(5)));
    let written = lines(&path);
    let limited = written
        .iter()
        .filter(|l| l["event"] == "auth_failure")
        .count() as u64;
    assert!(
        (100..=110).contains(&limited),
        "burst of 100, got {limited}"
    );
    assert_eq!(
        written
            .iter()
            .filter(|l| l["event"] == "agent_joined")
            .count(),
        1
    );
    assert_eq!(audit.count(Reason::LegacySubject), 500);
    assert_eq!(limited + audit.suppressed(), 500);
    assert_eq!(audit.dropped(), 0);

    // Once the budget refills, the next line says how many were left out.
    std::thread::sleep(Duration::from_millis(120));
    audit.emit(Reason::LegacySubject, Fields::default());
    assert!(audit.flush(Duration::from_secs(5)));
    let last = lines(&path).pop().unwrap();
    assert_eq!(last["suppressed"].as_u64().unwrap(), 500 - limited);
}

#[cfg(unix)]
#[test]
fn the_file_is_private_and_follows_its_path_across_rotation() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (audit, path) = file_audit(&dir);
    audit.emit(Reason::Registered, Fields::default());
    assert!(audit.flush(Duration::from_secs(5)));
    // 0600 under any umask: it names identities and client addresses.
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let rotated = dir.path().join("audit.jsonl.1");
    std::fs::rename(&path, &rotated).unwrap();
    std::thread::sleep(Duration::from_millis(1100)); // past the rotation check
    audit.emit(Reason::PresenceTimeout, Fields::default());
    assert!(audit.flush(Duration::from_secs(5)));
    assert_eq!(lines(&rotated).len(), 1);
    let fresh = lines(&path);
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0]["event"], "agent_left");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn destinations_parse_and_an_unwritable_file_fails_at_install() {
    assert_eq!("stderr".parse(), Ok(Destination::Stderr));
    assert_eq!("stdout".parse(), Ok(Destination::Stdout));
    assert_eq!("off".parse(), Ok(Destination::Off));
    assert_eq!(
        "/var/log/hub/audit.jsonl".parse(),
        Ok(Destination::File("/var/log/hub/audit.jsonl".into()))
    );
    assert!("".parse::<Destination>().is_err());

    let audit = Audit::new();
    let missing = std::path::PathBuf::from("/nonexistent-dir-for-audit-test/audit.jsonl");
    assert!(audit.install(&Destination::File(missing)).is_err());
    audit.install(&Destination::Off).unwrap();
    audit.emit(Reason::Replay, Fields::default());
    assert_eq!(audit.count(Reason::Replay), 1);
}

#[test]
fn prometheus_exports_every_reason_from_zero() {
    let audit = Audit::new();
    audit.emit(Reason::Oversize, Fields::default());
    audit.emit(Reason::Oversize, Fields::default());
    let text = audit.render_prometheus();
    assert!(text.contains("# TYPE nats_hub_security_events_total counter\n"));
    assert!(text.contains(
        "nats_hub_security_events_total{event=\"message_dropped\",reason=\"oversize\"} 2\n"
    ));
    for reason in Reason::ALL {
        let series = format!(
            "nats_hub_security_events_total{{event=\"{}\",reason=\"{}\"}} ",
            reason.event().as_str(),
            reason.as_str()
        );
        assert!(text.contains(&series), "{series} is not exported");
    }
    assert!(text.contains("nats_hub_audit_suppressed_total 0\n"));
    assert!(text.contains("nats_hub_audit_dropped_total 0\n"));
    for line in text.lines().filter(|l| !l.starts_with('#')) {
        let value = line.rsplit(' ').next().unwrap();
        assert!(value.parse::<u64>().is_ok(), "bad sample line: {line}");
    }
}
