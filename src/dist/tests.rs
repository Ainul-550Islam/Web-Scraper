//! Unit corpus for the distributed-mode (Redis) module.
//!
//! The distributed engine's Redis-facing paths are exercised end-to-end by
//! the live integration tests (`tests/dist.rs`, gated on the `redis`
//! feature); these unit tests pin the pure decision logic — key
//! construction, admission/expiry math, dead-letter shaping, output
//! sharding and dedup normalization — that the Redis scripts build on.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{Config, SinkCfg, TargetCfg};
use crate::dist::{
    configured_target, dead_letter_entry, dedup_key, expire_at, is_prequarantined_corrupt_payload,
    lease_key, queued_job_url, shard_output, Job,
};
use url::Url;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[test]
fn lease_key_is_deterministic_and_prefixed() {
    let a = lease_key("http://example.test/page");
    let b = lease_key("http://example.test/page");
    assert_eq!(a, b, "same payload must map to the same lease key");
    assert!(a.starts_with("lease:"), "key carries the lease prefix: {a}");
    // 24 hex chars = the documented 12-byte SHA-256 prefix.
    let digest = a.trim_start_matches("lease:");
    assert_eq!(digest.len(), 24);
    assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));

    let other = lease_key("http://example.test/other");
    assert_ne!(a, other, "different payloads must not collide");
}

#[test]
fn expire_at_follows_the_job_max_age_budget() {
    let mut cfg = Config::default();
    assert_eq!(cfg.scheduling.job_max_age_secs, 0);
    assert!(expire_at(&cfg).is_none(), "zero budget means no expiry");

    cfg.scheduling.job_max_age_secs = 3600;
    let exp = expire_at(&cfg).expect("positive budget yields an expiry");
    let now = now_secs();
    assert!(
        exp >= now + 3600 && exp <= now + 3600 + 5,
        "expiry is now + budget (got {exp}, now {now})"
    );
}

#[test]
fn prequarantine_marker_is_detected() {
    let normal = Job {
        url: "http://example.test/".into(),
        depth: 0,
        target: 0,
        attempts: 0,
        expires_at: None,
    };
    assert!(!is_prequarantined_corrupt_payload(&normal));

    let corrupt = Job {
        url: String::new(),
        depth: 0,
        target: usize::MAX,
        attempts: u32::MAX,
        expires_at: None,
    };
    assert!(
        is_prequarantined_corrupt_payload(&corrupt),
        "the corruption marker (empty url + MAX target/attempts) is quarantined"
    );
}

#[test]
fn dead_letter_entry_shapes_and_redacts() {
    let job = Job {
        url: "http://user:secret@example.test/page?token=abc".into(),
        depth: 1,
        target: 2,
        attempts: 3,
        expires_at: None,
    };
    let entry = dead_letter_entry("harvest", &job, Some("t-2"), "request failed");

    assert_eq!(entry["queue"], "harvest");
    assert_eq!(entry["target_index"], 2);
    assert_eq!(entry["attempts"], 3);
    assert_eq!(entry["target"], "t-2");
    assert_eq!(entry["reason"], "request failed");
    // Credentials must never reach the dead-letter file, and an entry whose
    // URL was redacted must never be retried blindly.
    let redacted = entry["url"].as_str().unwrap();
    assert!(
        !redacted.contains("secret"),
        "credentials redacted: {redacted}"
    );
    assert_eq!(entry["retryable"], false);

    // A credential-free URL stays retryable and is not marked otherwise.
    let clean = Job {
        url: "http://example.test/page".into(),
        depth: 0,
        target: 0,
        attempts: 1,
        expires_at: None,
    };
    let entry = dead_letter_entry("harvest", &clean, None, "timeout");
    assert_eq!(entry["url"], "http://example.test/page");
    assert!(
        entry.get("retryable").is_none(),
        "clean URLs stay retryable"
    );
    assert!(entry.get("target").is_none(), "target omitted when unknown");
}

#[test]
fn queued_job_url_validates() {
    assert!(queued_job_url("http://example.test/page").is_ok());
    assert!(queued_job_url("  ").is_err(), "blank URLs are rejected");
    assert!(
        queued_job_url("not a url").is_err(),
        "non-absolute URLs are rejected"
    );
    assert!(queued_job_url("").is_err());
}

#[test]
fn configured_target_bounds_checks() {
    let targets = vec![TargetCfg::default(), TargetCfg::default()];
    let t = configured_target(&targets, 1).expect("in-range index resolves");
    assert_eq!(t.id, targets[1].id);

    let err = configured_target(&targets, 2).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("out of range") && msg.contains("2"), "{msg}");

    let err = configured_target(&[], 0).unwrap_err();
    assert!(err.to_string().contains("0 configured targets"));
}

#[test]
fn shard_output_renames_file_sinks_per_worker() {
    let mut cfg = Config::default();
    cfg.output = SinkCfg::Jsonl {
        path: std::path::PathBuf::from("/tmp/out/results.jsonl"),
    };
    shard_output(&mut cfg);
    let new = match &cfg.output {
        SinkCfg::Jsonl { path } => path.clone(),
        other => panic!("jsonl sink stayed jsonl: {other:?}"),
    };
    assert_eq!(
        new.file_name().unwrap().to_str().unwrap(),
        format!("results.p{}.jsonl", std::process::id()),
        "worker shard filename carries the pid"
    );

    // CSV sinks shard the same way; non-file sinks are left untouched.
    let mut cfg = Config::default();
    cfg.output = SinkCfg::Csv {
        path: std::path::PathBuf::from("/tmp/out/out.csv"),
    };
    shard_output(&mut cfg);
    assert!(matches!(&cfg.output, SinkCfg::Csv { .. }));

    let mut cfg = Config::default();
    cfg.output = SinkCfg::Sqlite {
        path: std::path::PathBuf::from("/tmp/out/out.db"),
    };
    let before = format!("{:?}", cfg.output);
    shard_output(&mut cfg);
    assert_eq!(
        format!("{:?}", cfg.output),
        before,
        "sqlite sink is not sharded"
    );
}

#[test]
fn dedup_key_normalizes_to_host_path_query() {
    let a = Url::parse("https://example.test/a/b?x=1").unwrap();
    let b = Url::parse("http://example.test/a/b?x=1").unwrap();
    assert_eq!(
        dedup_key(&a),
        dedup_key(&b),
        "scheme does not affect the dedup key"
    );

    let with_query = Url::parse("http://example.test/a?x=1").unwrap();
    let without = Url::parse("http://example.test/a").unwrap();
    assert_ne!(
        dedup_key(&with_query),
        dedup_key(&without),
        "query strings differentiate dedup keys"
    );

    let root = Url::parse("http://example.test/").unwrap();
    assert_eq!(dedup_key(&root), "example.test/");
}
