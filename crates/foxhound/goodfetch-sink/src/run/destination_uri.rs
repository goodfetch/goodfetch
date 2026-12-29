//! Destination URI/DSN egress judging and credential-component redaction for
//! built-in Sinks (ADRs 0015, 0026 and 0067): parses multi-host MongoDB URIs,
//! `mongodb+srv://`, libpq `key=value` PostgreSQL DSNs, and standard URLs so
//! every destination host is judged against the Run's egress policy and every
//! embedded credential component is registered with the Run's [`Mask`].

use goodfetch_engine::mask::{Mask, Reach};
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_protocol::foxhound::sink::{is_credential_property, is_credential_query_key};
use secrecy::SecretString;
use url::Url;

pub(super) async fn judge_destination_endpoint_with(
    endpoint: &NotificationEndpoint,
    no_private_endpoints: bool,
    destination: &str,
) -> Result<(), String> {
    let trimmed = destination.trim();
    if let Some(is_srv) = mongodb_uri_scheme(trimmed) {
        return judge_mongodb_uri_with(endpoint, no_private_endpoints, trimmed, is_srv).await;
    }
    if is_object_store_uri(trimmed) {
        return judge_object_store_uri_with(endpoint, trimmed).await;
    }
    let Ok(url) = Url::parse(trimmed) else {
        return judge_libpq_dsn_with(endpoint, trimmed).await;
    };
    let endpoint_param = url
        .query_pairs()
        .find(|(k, _)| k == "endpoint" || k == "emulator_host")
        .map(|(_, v)| v.into_owned());
    if let Some(ep) = endpoint_param
        && let Ok(ep_url) = Url::parse(&ep).or_else(|_| Url::parse(&format!("http://{ep}")))
        && matches!(ep_url.scheme(), "http" | "https")
    {
        endpoint
            .judge(&ep_url)
            .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
        if let Some(host) = ep_url.host_str() {
            let port = ep_url
                .port_or_known_default()
                .unwrap_or(if ep_url.scheme() == "https" { 443 } else { 80 });
            endpoint
                .judge_host(ep_url.as_str(), host, port)
                .await
                .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
        }
        return Ok(());
    }
    if let Some(default_port) = default_port_for_scheme(url.scheme())
        && let Some(host) = url.host_str()
    {
        let port = url.port().unwrap_or(default_port);
        let named = format!("{}://{host}:{port}", url.scheme());
        endpoint
            .judge_host(&named, host, port)
            .await
            .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
    }
    Ok(())
}

/// Returns whether `trimmed` uses an object-storage Sink scheme (`s3://`, `gs://`, `az://`).
fn is_object_store_uri(trimmed: &str) -> bool {
    trimmed.split_once("://").is_some_and(|(scheme, _)| {
        goodfetch_engine::object_storage::Scheme::from_scheme_str(scheme).is_some()
    })
}

/// Resolves every concrete HTTP(S) endpoint URL an `s3://`, `gs://`, or `az://`
/// Sink destination will contact (default endpoints, custom `?endpoint=`, and
/// GCS `service_account_key` `token_uri`) through `goodfetch_engine::object_storage`
/// and judges every URL fail-closed before `probe()` (ADRs 0017 and 0026).
async fn judge_object_store_uri_with(
    endpoint: &NotificationEndpoint,
    trimmed: &str,
) -> Result<(), String> {
    const REFUSED: &str = "Sink destination endpoint refused by egress policy";
    let urls = goodfetch_engine::object_storage::sink_endpoint_urls(trimmed)
        .map_err(|_| REFUSED.to_owned())?;
    if urls.is_empty() {
        return Err(REFUSED.to_owned());
    }
    for ep_url in urls {
        endpoint.judge(&ep_url).map_err(|_| REFUSED.to_owned())?;
        let Some(host) = ep_url.host_str() else {
            return Err(REFUSED.to_owned());
        };
        let Some(port) = ep_url.port_or_known_default() else {
            return Err(REFUSED.to_owned());
        };
        endpoint
            .judge_host(ep_url.as_str(), host, port)
            .await
            .map_err(|_| REFUSED.to_owned())?;
    }
    Ok(())
}

/// Returns `Some(true)` for `mongodb+srv://`, `Some(false)` for `mongodb://`,
/// and `None` for any other scheme.
fn mongodb_uri_scheme(trimmed: &str) -> Option<bool> {
    let (scheme, _) = trimmed.split_once("://")?;
    if scheme.eq_ignore_ascii_case("mongodb+srv") {
        Some(true)
    } else if scheme.eq_ignore_ascii_case("mongodb") {
        Some(false)
    } else {
        None
    }
}

fn parse_nonzero_port(raw: &str) -> Result<u16, String> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
    if port == 0 {
        return Err("Sink destination endpoint refused by egress policy".to_owned());
    }
    Ok(port)
}

fn parse_mongodb_query_proxy(query: &str) -> Result<Option<(String, u16)>, String> {
    let mut proxy_host: Option<String> = None;
    let mut proxy_port: Option<u16> = None;
    for pair in query.split('&') {
        if let Some((raw_key, raw_val)) = pair.split_once('=') {
            let key = crate::contract::percent_decode(raw_key);
            if key.eq_ignore_ascii_case("proxyhost") && !raw_val.is_empty() {
                let decoded = crate::contract::percent_decode(raw_val);
                let host = decoded
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .unwrap_or(&decoded);
                if host.is_empty() || host.contains('/') {
                    return Err("Sink destination endpoint refused by egress policy".to_owned());
                }
                proxy_host = Some(host.to_owned());
            } else if key.eq_ignore_ascii_case("proxyport") && !raw_val.is_empty() {
                let decoded = crate::contract::percent_decode(raw_val);
                proxy_port = Some(parse_nonzero_port(decoded.trim())?);
            }
        }
    }
    Ok(proxy_host.map(|host| (host, proxy_port.unwrap_or(1080))))
}

enum MongoHostEntry {
    Tcp(String, u16),
    UnixSocket,
}

fn parse_mongodb_host_entry(entry: &str, refused: &str) -> Result<MongoHostEntry, String> {
    if entry.is_empty() {
        return Err(refused.to_owned());
    }
    if let Some(rest) = entry.strip_prefix('[') {
        let Some((ipv6, after_bracket)) = rest.split_once(']') else {
            return Err(refused.to_owned());
        };
        if ipv6.is_empty() {
            return Err(refused.to_owned());
        }
        let port = if after_bracket.is_empty() {
            27017
        } else if let Some(port_str) = after_bracket.strip_prefix(':') {
            parse_nonzero_port(port_str)?
        } else {
            return Err(refused.to_owned());
        };
        return Ok(MongoHostEntry::Tcp(ipv6.to_owned(), port));
    }
    let decoded = crate::contract::percent_decode(entry);
    if decoded.starts_with('/')
        || std::path::Path::new(&decoded)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sock"))
        || decoded.eq_ignore_ascii_case(".sock")
    {
        return Ok(MongoHostEntry::UnixSocket);
    }
    let (raw_name, port) = if let Some((h, p)) = entry.split_once(':') {
        if p.contains(':') {
            return Err(refused.to_owned());
        }
        (h, parse_nonzero_port(p)?)
    } else {
        (entry, 27017)
    };
    let host = crate::contract::percent_decode(raw_name);
    if host.is_empty() || host.contains('/') {
        return Err(refused.to_owned());
    }
    Ok(MongoHostEntry::Tcp(host, port))
}

/// Explicitly parses and judges `mongodb://` (including multi-host replica-set
/// seed lists, IPv6 literals, Unix sockets, and `proxyHost`/`proxyPort`) and
/// `mongodb+srv://` URIs without ever falling through to `judge_libpq_dsn`.
async fn judge_mongodb_uri_with(
    endpoint: &NotificationEndpoint,
    no_private_endpoints: bool,
    trimmed: &str,
    is_srv: bool,
) -> Result<(), String> {
    const REFUSED: &str = "Sink destination endpoint refused by egress policy";
    let (_, after_scheme) = trimmed
        .split_once("://")
        .ok_or_else(|| REFUSED.to_owned())?;
    let authority_end = after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let seed_list = match authority.rfind('@') {
        Some(at_pos) => &authority[at_pos + 1..],
        None => authority,
    };
    let seed_list = seed_list.split_once('#').map_or(seed_list, |(h, _)| h);
    if seed_list.is_empty() {
        return Err(REFUSED.to_owned());
    }

    let mut targets: Vec<(String, u16)> = Vec::new();
    let mut saw_unix_socket = false;

    if is_srv {
        if seed_list.contains(',')
            || seed_list.contains(':')
            || seed_list.contains('[')
            || seed_list.contains(']')
        {
            return Err(REFUSED.to_owned());
        }
        let host = crate::contract::percent_decode(seed_list);
        if host.is_empty() || host.contains('/') {
            return Err(REFUSED.to_owned());
        }
        if no_private_endpoints {
            return Err(format!(
                "{REFUSED}: mongodb+srv:// is disallowed under egress.no_private_endpoints"
            ));
        }
        targets.push((host, 27017));
    } else {
        for entry in seed_list.split(',') {
            match parse_mongodb_host_entry(entry, REFUSED)? {
                MongoHostEntry::UnixSocket => {
                    if no_private_endpoints {
                        return Err(REFUSED.to_owned());
                    }
                    saw_unix_socket = true;
                }
                MongoHostEntry::Tcp(host, port) => targets.push((host, port)),
            }
        }
        if targets.is_empty() && !saw_unix_socket {
            return Err(REFUSED.to_owned());
        }
    }

    if let Some(q_offset) = after_scheme[authority_end..].find('?') {
        let query = &after_scheme[authority_end + q_offset + 1..];
        if let Some(proxy_target) = parse_mongodb_query_proxy(query)? {
            targets.push(proxy_target);
        }
    }

    let scheme_label = if is_srv { "mongodb+srv" } else { "mongodb" };
    for (host, port) in targets {
        let named = if host.contains(':') {
            format!("{scheme_label}://[{host}]:{port}")
        } else {
            format!("{scheme_label}://{host}:{port}")
        };
        endpoint
            .judge_host(&named, &host, port)
            .await
            .map_err(|_| REFUSED.to_owned())?;
    }
    Ok(())
}

async fn judge_libpq_dsn_with(
    endpoint: &NotificationEndpoint,
    destination: &str,
) -> Result<(), String> {
    let (hosts, port) = parse_libpq_hosts_and_port(destination);
    for host in hosts {
        if host.is_empty() || host.starts_with('/') {
            continue;
        }
        let named = format!("postgres://{host}:{port}");
        endpoint
            .judge_host(&named, &host, port)
            .await
            .map_err(|_| "Sink destination endpoint refused by egress policy".to_owned())?;
    }
    Ok(())
}

fn default_port_for_scheme(scheme: &str) -> Option<u16> {
    match scheme {
        "postgres" | "postgresql" => Some(5432),
        "mysql" => Some(3306),
        "mongodb" | "mongodb+srv" => Some(27017),
        "sftp" => Some(22),
        "ftp" => Some(21),
        "ftps" => Some(990),
        _ => None,
    }
}

/// Extracts `host` (comma-separated in libpq) and `port` (default 5432) from
/// a libpq `key=value` PostgreSQL connection string.
fn parse_libpq_hosts_and_port(dsn: &str) -> (Vec<String>, u16) {
    let mut hosts = Vec::new();
    let mut port = 5432_u16;
    let bytes = dsn.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = &dsn[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    value.push(bytes[i] as char);
                    i += 1;
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    value.push(bytes[i] as char);
                    i += 1;
                }
            }
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            value.push_str(&dsn[val_start..i]);
        }
        match key {
            "host" | "hostaddr" => {
                for entry in value.split(',') {
                    let trimmed = entry.trim();
                    if !trimmed.is_empty() {
                        hosts.push(trimmed.to_owned());
                    }
                }
            }
            "port" => {
                if let Some(first) = value.split(',').next()
                    && let Ok(parsed) = first.trim().parse::<u16>()
                {
                    port = parsed;
                }
            }
            _ => {}
        }
    }
    (hosts, port)
}

/// Registers credential parts embedded inside a Sink destination URL (userinfo
/// password and sensitive credential query values) with the Run's [`Mask`] so
/// that an upstream error echoing only the password or query token is still
/// redacted in Notifications, dead letters and logs without over-masking normal
/// Run outputs or Records (ADRs 0015 and 0067).
fn join_secret_variants(mask: &Mask, placeholder: &str, raw: &str) {
    if raw.is_empty() {
        return;
    }
    mask.join(
        placeholder,
        &SecretString::from(raw.to_owned()),
        Reach::Value,
    );
    let decoded = crate::contract::percent_decode(raw);
    if !decoded.is_empty() && decoded != raw {
        mask.join(placeholder, &SecretString::from(decoded), Reach::Value);
    }
}

fn mask_query_secret(mask: &Mask, placeholder: &str, raw_key: &str, raw_value: &str) {
    if raw_value.is_empty() {
        return;
    }
    let key = crate::contract::percent_decode(raw_key);
    if key.eq_ignore_ascii_case("authMechanismProperties") {
        for candidate in [
            raw_value.to_owned(),
            crate::contract::percent_decode(raw_value),
        ] {
            for prop in candidate.split(',') {
                if let Some((prop_key, prop_val)) = prop.split_once(':')
                    && is_credential_property(prop_key)
                {
                    join_secret_variants(mask, placeholder, prop_val.trim());
                }
            }
        }
        return;
    }
    if is_credential_query_key(&key) {
        join_secret_variants(mask, placeholder, raw_value);
    }
}

pub(super) fn mask_destination_components(placeholder: &str, destination: &str, mask: &Mask) {
    let trimmed = destination.trim();
    if !trimmed.is_empty() && trimmed != destination {
        mask.join(
            placeholder,
            &SecretString::from(trimmed.to_owned()),
            Reach::Value,
        );
    }
    let is_mongodb = mongodb_uri_scheme(trimmed).is_some();
    if is_mongodb && let Some((_, after_scheme)) = trimmed.split_once("://") {
        let authority_end = after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let userinfo = &authority[..at_pos];
            if let Some((user, pass)) = userinfo.split_once(':') {
                join_secret_variants(mask, placeholder, user);
                join_secret_variants(mask, placeholder, pass);
                if let Some((_, suffix)) = pass.split_once('#') {
                    join_secret_variants(mask, placeholder, suffix);
                }
            } else {
                join_secret_variants(mask, placeholder, userinfo);
            }
        }
        if let Some(q_offset) = after_scheme[authority_end..].find('?') {
            let query = &after_scheme[authority_end + q_offset + 1..];
            for pair in query.split('&') {
                if let Some((key, value)) = pair.split_once('=') {
                    mask_query_secret(mask, placeholder, key, value);
                }
            }
        }
    }
    let Ok(url) = Url::parse(trimmed) else {
        return;
    };
    if is_mongodb && !url.username().is_empty() {
        join_secret_variants(mask, placeholder, url.username());
    }
    if let Some(password) = url.password() {
        join_secret_variants(mask, placeholder, password);
    }
    for (key, value) in url.query_pairs() {
        mask_query_secret(mask, placeholder, &key, &value);
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::mask::{Masks, Redaction, Scope as MaskScope};
    use goodfetch_engine::notification_endpoint::NotificationEndpoint;
    use goodfetch_engine::settings::{Layers, Policy, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use super::{judge_destination_endpoint_with, mask_destination_components};

    fn endpoint_with_policy(no_private_endpoints: bool) -> NotificationEndpoint {
        let policy_val = if no_private_endpoints {
            json!({ "egress": { "no_private_endpoints": true } })
        } else {
            json!({})
        };
        let serde_json::Value::Object(policy) = policy_val else {
            unreachable!("object");
        };
        let layers = Layers {
            operator_policy: Policy {
                settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Foxhound)
                    .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        };
        let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
        NotificationEndpoint::of(
            &resolved,
            Clock::system(),
            TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
        )
    }

    #[test]
    fn mongodb_egress_judge_blocks_multihost_ssrf_and_srv_under_no_private_endpoints() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let strict = endpoint_with_policy(true);
            let relaxed = endpoint_with_policy(false);

            // Multi-host replica set with a private/loopback/metadata second member must be refused.
            for refused_uri in [
                "mongodb://127.0.0.1:27017/goodfetch",
                "mongodb://93.184.216.34:27017,127.0.0.1:27017/goodfetch",
                "mongodb://93.184.216.34:27017,10.0.0.1:27017/goodfetch",
                "  mongodb://user:p%23ss@93.184.216.34:27017,169.254.169.254:27017/goodfetch?replicaSet=rs0  ",
                "mongodb://93.184.216.34:27017,[::1]:27017/goodfetch",
                "mongodb://93.184.216.34:27017/goodfetch?proxyHost=127.0.0.1&proxyPort=1080",
                "mongodb://93.184.216.34:27017/goodfetch?appName=a#b&proxyHost=127.0.0.1&proxyPort=1080",
                "mongodb+srv://cluster0.example.net/goodfetch",
                "MONGODB+SRV://cluster0.example.net/goodfetch",
                "mongodb://%2Ftmp%2Fmongodb-27017.sock/goodfetch",
                "mongodb://mongodb-27017.sock/goodfetch",
                "mongodb://run%2Fmongodb-27017.sock/goodfetch",
                "mongodb:///goodfetch",
                "mongodb://93.184.216.34:0/goodfetch",
                "mongodb://93.184.216.34:notaport/goodfetch",
            ] {
                assert!(
                    judge_destination_endpoint_with(&strict, true, refused_uri)
                        .await
                        .is_err(),
                    "must refuse `{refused_uri}` under egress.no_private_endpoints"
                );
            }

            // Invalid multi-host SRV URI is refused even when no_private_endpoints is off.
            assert!(
                judge_destination_endpoint_with(
                    &relaxed,
                    false,
                    "mongodb+srv://a.example.net,b.example.net/goodfetch",
                )
                .await
                .is_err(),
                "multi-host mongodb+srv must be refused"
            );

            // All-public multi-host URI is allowed under strict egress policy.
            judge_destination_endpoint_with(
                &strict,
                true,
                "mongodb://93.184.216.34:27017,93.184.216.35:27018/goodfetch?replicaSet=rs0",
            )
            .await
            .expect("public multi-host mongodb URI must be allowed");

            // Loopback multi-host and SRV are allowed when no_private_endpoints is off.
            judge_destination_endpoint_with(
                &relaxed,
                false,
                "mongodb://127.0.0.1:27017,127.0.0.1:27018/goodfetch",
            )
            .await
            .expect("loopback multi-host allowed when no_private_endpoints is false");
            judge_destination_endpoint_with(
                &relaxed,
                false,
                "mongodb+srv://cluster0.example.net/goodfetch",
            )
            .await
            .expect("mongodb+srv allowed when no_private_endpoints is false");
            judge_destination_endpoint_with(
                &relaxed,
                false,
                "mongodb://mongodb-27017.sock/goodfetch",
            )
            .await
            .expect("relative .sock Unix socket allowed when no_private_endpoints is false");
        });
    }

    #[test]
    fn mask_destination_components_scrubs_multihost_mongodb_credentials_and_query_secrets() {
        let masks = Masks::new();
        let run_mask = masks.for_run(Redaction::On);
        let uri = "  mongodb://user_canary_991:pass%23word_canary_772@host1.example:27017,host2.example:27017/goodfetch?tlsCertificateKeyFilePassword=tls_secret_canary_331&proxyPassword=proxy_secret_canary_442&authMechanismProperties=AWS_SESSION_TOKEN:aws_session_canary_553,SERVICE_NAME:mongodb  ";
        mask_destination_components("sinks.mongo.destination", uri, &run_mask);

        for secret in [
            "user_canary_991",
            "pass%23word_canary_772",
            "pass#word_canary_772",
            "tls_secret_canary_331",
            "proxy_secret_canary_442",
            "aws_session_canary_553",
        ] {
            let line = format!("echo {secret} end");
            let masked_kept = masks.apply(&line, MaskScope::Kept);
            assert!(
                !masked_kept.contains(secret),
                "Kept mask leaked `{secret}`: {masked_kept}"
            );
            let masked_ret = masks.apply(&line, MaskScope::Returned);
            assert!(
                !masked_ret.contains(secret),
                "Returned mask leaked `{secret}`: {masked_ret}"
            );
        }

        // Unescaped `#` in password on multi-host URI, and `#` inside query values before secrets.
        let masks2 = Masks::new();
        let run_mask2 = masks2.for_run(Redaction::On);
        let hash_uri = "mongodb://user_hash_881:raw#pass_canary_882@h1.example:27017,h2.example:27017/db?appName=a#b&authMechanismProperties=AWS_SESSION_TOKEN:aws_after_hash_canary_664";
        mask_destination_components("sinks.mongo.destination", hash_uri, &run_mask2);
        for secret in [
            "user_hash_881",
            "raw#pass_canary_882",
            "pass_canary_882",
            "aws_after_hash_canary_664",
        ] {
            let line = format!("err {secret}");
            let masked = masks2.apply(&line, MaskScope::Kept);
            assert!(
                !masked.contains(secret),
                "hash URI mask leaked `{secret}`: {masked}"
            );
        }
    }

    #[test]
    fn object_store_egress_judge_resolves_default_custom_and_token_uri_fail_closed() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let strict = endpoint_with_policy(true);
            let relaxed = endpoint_with_policy(false);

            // Private custom endpoints, emulator, malformed endpoints, missing Azure account,
            // and invalid GCS service_account_key must fail closed under strict policy.
            for refused_uri in [
                "s3://bucket/prefix?endpoint=http://127.0.0.1:9000",
                "s3://bucket/prefix?endpoint=http://169.254.169.254:9000",
                "s3://bucket/prefix?endpoint=not-a-url",
                "s3://bucket/prefix?endpoint=ftp://example.com",
                "gs://bucket/prefix?endpoint=http://127.0.0.1:4443",
                "gs://bucket/prefix?service_account_key=not-json",
                "az://container/prefix?use_emulator=true",
                "az://container/prefix?endpoint=http://10.0.0.5:10000/acct",
                "az://container/prefix",
            ] {
                assert!(
                    judge_destination_endpoint_with(&strict, true, refused_uri)
                        .await
                        .is_err(),
                    "must refuse `{refused_uri}` under egress.no_private_endpoints"
                );
            }

            // Default cloud endpoints resolved via `network.resolve` to loopback must ALSO be refused!
            let serde_json::Value::Object(policy_obj) = json!({
                "egress": { "no_private_endpoints": true },
                "network": { "resolve": { "s3.us-east-1.amazonaws.com": ["127.0.0.1"], "storage.googleapis.com": ["127.0.0.1"], "acct.blob.core.windows.net": ["127.0.0.1"] } }
            }) else {
                unreachable!("object");
            };
            let layers = Layers {
                operator_policy: Policy {
                    settings: Values::read(
                        SettingsLayer::OperatorPolicy,
                        &policy_obj,
                        Product::Foxhound,
                    )
                    .unwrap(),
                    ..Policy::default()
                },
                ..Layers::default()
            };
            let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
            let strict_pinned = NotificationEndpoint::of(
                &resolved,
                Clock::system(),
                TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
            );
            for default_uri in [
                "s3://my-bucket/prefix",
                "gs://my-bucket/prefix",
                "az://acct:a2V5@container/prefix",
            ] {
                assert!(
                    judge_destination_endpoint_with(&strict_pinned, true, default_uri)
                        .await
                        .is_err(),
                    "must refuse default endpoint `{default_uri}` when host resolves to loopback"
                );
            }

            // Loopback custom endpoint is allowed when no_private_endpoints is false.
            judge_destination_endpoint_with(
                &relaxed,
                false,
                "s3://bucket/prefix?endpoint=http://127.0.0.1:9000",
            )
            .await
            .expect("loopback s3 endpoint allowed when no_private_endpoints is false");
        });
    }

    #[test]
    fn object_store_egress_judge_refuses_valid_service_account_with_private_token_uri() {
        const TEST_SERVICE_ACCOUNT_PEM: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../goodfetch-secret-providers/tests/fixtures/service-account-key.pem"
        ));

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let serde_json::Value::Object(public_storage_obj) = json!({
                "egress": { "no_private_endpoints": true },
                "network": {
                    "resolve": {
                        "storage.googleapis.com": ["93.184.216.34"],
                        "oauth2.googleapis.com": ["93.184.216.35"]
                    }
                }
            }) else {
                unreachable!("object");
            };
            let layers = Layers {
                operator_policy: Policy {
                    settings: Values::read(
                        SettingsLayer::OperatorPolicy,
                        &public_storage_obj,
                        Product::Foxhound,
                    )
                    .unwrap(),
                    ..Policy::default()
                },
                ..Layers::default()
            };
            let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
            let strict_public_storage = NotificationEndpoint::of(
                &resolved,
                Clock::system(),
                TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
            );

            for private_token_uri in [
                "http://169.254.169.254/token",
                "http://127.0.0.1:9999/token",
            ] {
                let sa_json = json!({
                    "type": "service_account",
                    "client_email": "sink@goodfetch.iam.gserviceaccount.com",
                    "private_key": TEST_SERVICE_ACCOUNT_PEM,
                    "token_uri": private_token_uri,
                })
                .to_string();
                let mut gcs_url = super::Url::parse("gs://my-bucket/prefix").unwrap();
                gcs_url
                    .query_pairs_mut()
                    .append_pair("service_account_key", &sa_json);
                assert!(
                    judge_destination_endpoint_with(&strict_public_storage, true, gcs_url.as_str())
                        .await
                        .is_err(),
                    "must refuse valid service_account_key with private token_uri `{private_token_uri}`"
                );
            }

            let public_sa_json = json!({
                "type": "service_account",
                "client_email": "sink@goodfetch.iam.gserviceaccount.com",
                "private_key": TEST_SERVICE_ACCOUNT_PEM,
                "token_uri": "https://oauth2.googleapis.com/token",
            })
            .to_string();
            let mut public_gcs_url = super::Url::parse("gs://my-bucket/prefix").unwrap();
            public_gcs_url
                .query_pairs_mut()
                .append_pair("service_account_key", &public_sa_json);
            judge_destination_endpoint_with(&strict_public_storage, true, public_gcs_url.as_str())
                .await
                .expect("valid service_account_key with public storage and token_uri must pass");
        });
    }
}
