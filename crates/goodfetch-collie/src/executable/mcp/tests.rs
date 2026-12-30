//! Unit tests for `goodfetch-collie mcp`'s Streamable HTTP TLS activation
//! seam (`activate_http_tls` delegating to `Exposure::record_upstream`,
//! ADR 0049).

use std::net::SocketAddr;
use std::sync::Arc;

use goodfetch_engine::audit::AuditLog;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::endpoint::Termination;
use goodfetch_engine::home::Home;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_mcp::transports::HttpTls;
use goodfetch_protocol::audit::{Actor, TLS_TERMINATED_UPSTREAM};
use goodfetch_protocol::daemon::TrustedProxy;
use serde_json::json;

use super::activate_http_tls;

#[test]
fn activate_http_tls_upstream_records_audit_entry_through_exposure() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let bind = SocketAddr::from(([127, 0, 0, 1], 8080));
    let proxies = vec![
        TrustedProxy::parse("127.0.0.1").unwrap(),
        TrustedProxy::parse("10.0.0.0/8").unwrap(),
    ];

    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let audit = AuditLog::of(&home, None, Arc::new(owner.child()));

        let tls = activate_http_tls(
            Termination::Upstream(proxies),
            bind,
            &audit,
            Clock::system(),
            &owner,
        )
        .await;

        assert!(matches!(tls, HttpTls::Upstream(ref listed) if listed.len() == 2));

        let entries = audit.entries_after(0).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, TLS_TERMINATED_UPSTREAM.name);
        assert_eq!(entries[0].actor, Actor::Engine);
        assert_eq!(
            entries[0].details,
            json!({
                "address": "127.0.0.1:8080",
                "trusted_proxies": ["127.0.0.1/32", "10.0.0.0/8"],
            })
        );

        owner.stop().await;
    });
}

#[test]
fn activate_http_tls_plain_records_no_audit_entry() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let bind = SocketAddr::from(([127, 0, 0, 1], 8080));

    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let audit = AuditLog::of(&home, None, Arc::new(owner.child()));

        let tls =
            activate_http_tls(Termination::Plain, bind, &audit, Clock::system(), &owner).await;

        assert!(matches!(tls, HttpTls::Plain));
        assert_eq!(audit.entries_after(0).unwrap(), []);

        owner.stop().await;
    });
}
