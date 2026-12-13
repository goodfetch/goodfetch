//! A TLS `ClientHello` read from the first bytes of a connection, and its
//! JA4 fingerprint (the specification of `FoxIO`), ported from the lab's TLS
//! fingerprint relay (`rnd/lab/fixtures/tls-fingerprint.ts`).

use serde::Serialize;

/// What a `ClientHello` says of its client, GREASE values left out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ClientHello {
    pub(crate) ja4: String,
    /// The JA4 without `pre_shared_key` and `early_data`, which a resumed
    /// handshake adds, so one client compares with itself across
    /// resumptions.
    pub(crate) ja4_base: String,
    pub(crate) resumed: bool,
    /// The server name the client asked for, if any.
    pub(crate) sni: Option<String>,
    pub(crate) alpn: Vec<String>,
    /// The highest version offered: `13`, `12`, `11`, `10`, or `00`.
    pub(crate) version: String,
    pub(crate) ciphers: Vec<u16>,
    /// Extension types in the order sent.
    pub(crate) extensions: Vec<u16>,
    pub(crate) signature_algorithms: Vec<u16>,
}

/// Why the first bytes are no `ClientHello`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NotClientHello;

/// Parses the first TLS record of a connection. `Ok(None)` until the whole
/// record has arrived.
pub(crate) fn parse(buffer: &[u8]) -> Result<Option<ClientHello>, NotClientHello> {
    const HANDSHAKE: u8 = 22;
    const CLIENT_HELLO: u8 = 1;
    let Some(&kind) = buffer.first() else {
        return Ok(None);
    };
    if kind != HANDSHAKE {
        return Err(NotClientHello);
    }
    let Some(length) = buffer.get(3..5) else {
        return Ok(None);
    };
    let record_end = 5 + usize::from(u16::from_be_bytes([length[0], length[1]]));
    let Some(record) = buffer.get(5..record_end) else {
        return Ok(None);
    };
    let mut reader = Reader(record);
    if reader.u8()? != CLIENT_HELLO {
        return Err(NotClientHello);
    }
    reader.skip(3)?;
    let legacy_version = reader.u16()?;
    reader.skip(32)?;
    let session_id = reader.u8()?;
    reader.skip(usize::from(session_id))?;
    let cipher_length = reader.u16()?;
    let mut cipher_reader = Reader(reader.take(usize::from(cipher_length))?);
    let mut ciphers = Vec::new();
    while !cipher_reader.0.is_empty() {
        ciphers.push(cipher_reader.u16()?);
    }
    let compression = reader.u8()?;
    reader.skip(usize::from(compression))?;
    let mut hello = Extensions::default();
    // A ClientHello with no extensions ends here.
    if !reader.0.is_empty() {
        let length = reader.u16()?;
        // The lab reads to the shorter of the extensions and the record.
        let available = usize::from(length).min(reader.0.len());
        let mut extensions = Reader(reader.take(available)?);
        while !extensions.0.is_empty() {
            let kind = extensions.u16()?;
            let length = extensions.u16()?;
            let data = extensions.take(usize::from(length))?;
            if !grease(kind) {
                hello.read(kind, data);
            }
        }
    }
    Ok(Some(hello.finish(legacy_version, &ciphers)))
}

/// GREASE values (RFC 8701), which a client draws anew for each connection:
/// the exact 16 values `0x0a0a`, `0x1a1a`, …, `0xfafa`.
fn grease(value: u16) -> bool {
    (value & 0x0f0f) == 0x0a0a && (value >> 8) == (value & 0x00ff)
}

/// A bounds-checked reader over a complete record: running out of bytes
/// means the record is no `ClientHello`.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], NotClientHello> {
        if length > self.0.len() {
            return Err(NotClientHello);
        }
        let (taken, rest) = self.0.split_at(length);
        self.0 = rest;
        Ok(taken)
    }

    fn skip(&mut self, length: usize) -> Result<(), NotClientHello> {
        self.take(length).map(|_| ())
    }

    fn u8(&mut self) -> Result<u8, NotClientHello> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, NotClientHello> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }
}

/// What the extensions say, read in order.
#[derive(Default)]
struct Extensions {
    types: Vec<u16>,
    sni: Option<String>,
    alpn: Vec<String>,
    /// Raw wire bytes of the first ALPN protocol entry, preserved for `FoxIO` JA4
    /// non-alphanumeric hex-nibble fallback.
    first_alpn_raw: Option<Vec<u8>>,
    versions: Vec<u16>,
    signature_algorithms: Vec<u16>,
}

impl Extensions {
    const SERVER_NAME: u16 = 0x0000;
    const ALPN: u16 = 0x0010;
    const SUPPORTED_VERSIONS: u16 = 0x002b;
    const SIGNATURE_ALGORITHMS: u16 = 0x000d;
    const PRE_SHARED_KEY: u16 = 0x0029;
    const EARLY_DATA: u16 = 0x002a;

    /// Reads one extension; a malformed one's data is left out, as the lab
    /// does.
    fn read(&mut self, kind: u16, data: &[u8]) {
        self.types.push(kind);
        match kind {
            Self::SERVER_NAME => {
                if data.len() > 5 {
                    let length = usize::from(u16::from_be_bytes([data[3], data[4]]));
                    let name = data.get(5..5 + length).unwrap_or(&data[5..]);
                    self.sni = Some(String::from_utf8_lossy(name).into_owned());
                }
            }
            Self::ALPN => {
                let mut at = 2;
                while let Some(&length) = data.get(at) {
                    let end = (at + 1 + usize::from(length)).min(data.len());
                    let raw = &data[at + 1..end];
                    if self.first_alpn_raw.is_none() {
                        self.first_alpn_raw = Some(raw.to_vec());
                    }
                    self.alpn.push(String::from_utf8_lossy(raw).into_owned());
                    at = end;
                }
            }
            Self::SUPPORTED_VERSIONS => {
                self.versions
                    .extend(pairs(data.get(1..).unwrap_or_default()));
            }
            Self::SIGNATURE_ALGORITHMS => {
                self.signature_algorithms
                    .extend(pairs(data.get(2..).unwrap_or_default()));
            }
            _ => {}
        }
    }

    fn finish(self, legacy_version: u16, ciphers: &[u16]) -> ClientHello {
        let top = self
            .versions
            .iter()
            .copied()
            .filter(|version| !grease(*version))
            .max()
            .unwrap_or(legacy_version);
        let version = match top {
            0x0304 => "13",
            0x0303 => "12",
            0x0302 => "11",
            0x0301 => "10",
            _ => "00",
        };
        let ciphers: Vec<u16> = ciphers
            .iter()
            .copied()
            .filter(|cipher| !grease(*cipher))
            .collect();
        // GREASE is ignored everywhere, signature algorithms included: Chrome
        // draws a new value for each connection.
        let signature_algorithms: Vec<u16> = self
            .signature_algorithms
            .into_iter()
            .filter(|algorithm| !grease(*algorithm))
            .collect();
        let alpn_code = alpn_code(self.first_alpn_raw.as_deref());
        let mut sorted_ciphers = ciphers.clone();
        sorted_ciphers.sort_unstable();
        let cipher_hash = if sorted_ciphers.is_empty() {
            EMPTY_HASH.to_owned()
        } else {
            sha12(&hex_list(&sorted_ciphers))
        };
        let fingerprint = |extensions: &[u16]| {
            let mut sorted: Vec<u16> = extensions
                .iter()
                .copied()
                .filter(|kind| *kind != Self::SERVER_NAME && *kind != Self::ALPN)
                .collect();
            sorted.sort_unstable();
            let mut hashed = hex_list(&sorted);
            if !signature_algorithms.is_empty() {
                hashed.push('_');
                hashed.push_str(&hex_list(&signature_algorithms));
            }
            let extensions_hash = if hashed.is_empty() {
                EMPTY_HASH.to_owned()
            } else {
                sha12(&hashed)
            };
            format!(
                "t{version}{}{:02}{:02}{alpn_code}_{cipher_hash}_{extensions_hash}",
                if self.sni.is_some() { 'd' } else { 'i' },
                ciphers.len().min(99),
                extensions.len().min(99),
            )
        };
        let unresumed: Vec<u16> = self
            .types
            .iter()
            .copied()
            .filter(|kind| *kind != Self::PRE_SHARED_KEY && *kind != Self::EARLY_DATA)
            .collect();
        ClientHello {
            ja4: fingerprint(&self.types),
            ja4_base: fingerprint(&unresumed),
            resumed: self.types.contains(&Self::PRE_SHARED_KEY),
            sni: self.sni,
            alpn: self.alpn,
            version: version.to_owned(),
            ciphers,
            extensions: self.types,
            signature_algorithms,
        }
    }
}

/// `FoxIO` JA4 placeholder hash when a filtered cipher or extension-plus-signature
/// input list is empty.
const EMPTY_HASH: &str = "000000000000";

/// `FoxIO` JA4 2-character ALPN identifier from the raw bytes of the first ALPN
/// entry: `"00"` when absent or empty, the first and last ASCII characters when
/// both are ASCII alphanumeric, otherwise the first lowercase hex nibble of the
/// first byte and the last lowercase hex nibble of the last byte.
fn alpn_code(first: Option<&[u8]>) -> String {
    let Some(bytes) = first.filter(|bytes| !bytes.is_empty()) else {
        return "00".to_owned();
    };
    let head = bytes[0];
    let tail = bytes[bytes.len() - 1];
    if head.is_ascii_alphanumeric() && tail.is_ascii_alphanumeric() {
        format!("{}{}", char::from(head), char::from(tail))
    } else {
        format!("{:x}{:x}", head >> 4, tail & 0x0f)
    }
}

/// Big-endian `u16` pairs, a trailing odd byte left out.
fn pairs(data: &[u8]) -> impl Iterator<Item = u16> + '_ {
    data.as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_be_bytes(*pair))
}

fn hex_list(values: &[u16]) -> String {
    values
        .iter()
        .map(|value| format!("{value:04x}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The first 12 hex digits of a SHA-256.
fn sha12(text: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    digest[..6].iter().fold(String::new(), |mut text, byte| {
        use std::fmt::Write as _;
        write!(text, "{byte:02x}").expect("invariant: writing to a String succeeds");
        text
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use sha2::{Digest as _, Sha256};

    use super::*;

    fn u16s(value: u16) -> [u8; 2] {
        value.to_be_bytes()
    }

    fn extension(kind: u16, data: &[u8]) -> Vec<u8> {
        let length = u16::try_from(data.len()).unwrap();
        [&u16s(kind)[..], &u16s(length), data].concat()
    }

    /// The lab's minimal TLS 1.3 `ClientHello`: GREASE in the ciphers and the
    /// extensions, SNI, ALPN `h2`, `supported_versions` and signature
    /// algorithms.
    fn hello(signature_grease: u16, pre_shared_key: bool) -> Vec<u8> {
        let name = b"localhost";
        let sni = [&u16s(12)[..], &[0], &u16s(9), name].concat();
        let alpn = [&u16s(3)[..], &[2], b"h2"].concat();
        let mut extensions = [
            extension(0x1a1a, &[]),
            extension(0x0000, &sni),
            extension(0x0010, &alpn),
            extension(0x002b, &[2, 0x03, 0x04]),
            extension(
                0x000d,
                &[
                    &u16s(6)[..],
                    &u16s(signature_grease),
                    &u16s(0x0403),
                    &u16s(0x0804),
                ]
                .concat(),
            ),
        ]
        .concat();
        if pre_shared_key {
            extensions.extend(extension(0x0029, &[0, 0]));
        }
        let extensions_length = u16::try_from(extensions.len()).unwrap();
        let body = [
            &u16s(0x0303)[..],
            &[7; 32],
            &[0],
            &u16s(6),
            &u16s(0x0a0a),
            &u16s(0x1302),
            &u16s(0x1301),
            &[1, 0],
            &u16s(extensions_length),
            &extensions,
        ]
        .concat();
        let body_length = u16::try_from(body.len()).unwrap();
        let handshake = [&[1, 0][..], &u16s(body_length), &body].concat();
        let handshake_length = u16::try_from(handshake.len()).unwrap();
        [&[22, 3, 1][..], &u16s(handshake_length), &handshake].concat()
    }

    /// The first 12 hex digits of a SHA-256, as JA4 truncates its hashes.
    fn sha12(text: &str) -> String {
        Sha256::digest(text.as_bytes())[..6]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .concat()
    }

    #[test]
    fn ja4_is_computed_without_grease_from_sorted_ciphers_and_extensions() {
        let parsed = parse(&hello(0x0a0a, false)).unwrap().unwrap();

        assert_eq!(parsed.sni.as_deref(), Some("localhost"));
        assert_eq!(parsed.alpn, ["h2"]);
        assert_eq!(
            parsed.ja4,
            format!(
                "t13d0204h2_{}_{}",
                sha12("1301,1302"),
                sha12("000d,002b_0403,0804")
            )
        );
    }

    #[test]
    fn an_incomplete_record_is_not_parsed_yet() {
        assert_eq!(parse(&hello(0x0a0a, false)[..20]), Ok(None));
    }

    #[test]
    fn bytes_that_are_no_handshake_are_refused() {
        assert_eq!(parse(b"GET / HTTP/1.1\r\n"), Err(NotClientHello));
    }

    #[rstest]
    #[case::grease_2a2a_and_5a5a(0x2a2a, 0x5a5a)]
    #[case::grease_0a0a_and_fafa(0x0a0a, 0xfafa)]
    fn grease_in_the_signature_algorithms_does_not_change_ja4(
        #[case] first: u16,
        #[case] second: u16,
    ) {
        assert_eq!(
            parse(&hello(first, false)).unwrap().unwrap().ja4,
            parse(&hello(second, false)).unwrap().unwrap().ja4
        );
    }

    #[test]
    fn a_resumed_handshake_changes_ja4_but_keeps_the_base_fingerprint() {
        let fresh = parse(&hello(0x0a0a, false)).unwrap().unwrap();
        let resumed = parse(&hello(0x0a0a, true)).unwrap().unwrap();

        assert!(resumed.resumed);
        assert!(!fresh.resumed);
        assert_ne!(resumed.ja4, fresh.ja4);
        assert_eq!(resumed.ja4_base, fresh.ja4);
    }

    fn custom_hello(ciphers: &[u16], extensions: &[Vec<u8>]) -> Vec<u8> {
        let mut cipher_bytes = Vec::with_capacity(ciphers.len() * 2);
        for &cipher in ciphers {
            cipher_bytes.extend(u16s(cipher));
        }
        let ext_bytes: Vec<u8> = extensions.concat();
        let mut body = [
            &u16s(0x0303)[..],
            &[7; 32],
            &[0],
            &u16s(u16::try_from(cipher_bytes.len()).unwrap()),
            &cipher_bytes,
            &[1, 0],
        ]
        .concat();
        if !ext_bytes.is_empty() {
            body.extend(u16s(u16::try_from(ext_bytes.len()).unwrap()));
            body.extend(&ext_bytes);
        }
        let body_length = u16::try_from(body.len()).unwrap();
        let handshake = [&[1, 0][..], &u16s(body_length), &body].concat();
        let handshake_length = u16::try_from(handshake.len()).unwrap();
        [&[22, 3, 1][..], &u16s(handshake_length), &handshake].concat()
    }

    #[test]
    fn grease_strips_only_the_16_rfc_8701_values_and_keeps_lookalikes() {
        let all_grease: Vec<u16> = (0_u16..16).map(|n| (n << 12) | 0x0a0a | (n << 4)).collect();
        assert_eq!(all_grease.len(), 16);
        assert_eq!(all_grease[0], 0x0a0a);
        assert_eq!(all_grease[15], 0xfafa);

        let lookalikes: [u16; 4] = [0x1a0a, 0x0a1a, 0x2a3a, 0xfa0a];

        let mut ciphers = all_grease.clone();
        ciphers.extend(lookalikes);

        let mut extensions: Vec<Vec<u8>> = all_grease.iter().map(|&g| extension(g, &[])).collect();
        for &look in &lookalikes {
            extensions.push(extension(look, &[]));
        }
        // Supported versions with GREASE + TLS 1.3 + a non-GREASE lookalike lower than 0x0304?
        // Test GREASE stripped from supported_versions while lookalike is preserved if higher:
        // Use 0x0304 (TLS 1.3) and GREASE values so TLS 1.3 wins, plus a separate test for lookalike in supported_versions.
        let mut sv_data = vec![0_u8];
        for &g in &all_grease {
            sv_data.extend(u16s(g));
        }
        sv_data.extend(u16s(0x0304));
        sv_data[0] = u8::try_from(sv_data.len() - 1).unwrap();
        extensions.push(extension(0x002b, &sv_data));

        let mut sig_data = vec![0_u8, 0_u8];
        for &g in &all_grease {
            sig_data.extend(u16s(g));
        }
        for &look in &lookalikes {
            sig_data.extend(u16s(look));
        }
        let sig_len = u16::try_from(sig_data.len() - 2).unwrap();
        sig_data[..2].copy_from_slice(&u16s(sig_len));
        extensions.push(extension(0x000d, &sig_data));

        let parsed = parse(&custom_hello(&ciphers, &extensions))
            .unwrap()
            .unwrap();

        assert_eq!(parsed.ciphers, lookalikes);
        assert_eq!(
            parsed.extensions,
            vec![0x1a0a, 0x0a1a, 0x2a3a, 0xfa0a, 0x002b, 0x000d]
        );
        assert_eq!(parsed.signature_algorithms, lookalikes);
        assert_eq!(parsed.version, "13");
        assert_eq!(
            parsed.ja4,
            format!(
                "t13i040600_{}_{}",
                sha12("0a1a,1a0a,2a3a,fa0a"),
                sha12("000d,002b,0a1a,1a0a,2a3a,fa0a_1a0a,0a1a,2a3a,fa0a")
            )
        );

        // Non-GREASE lookalike in supported_versions (0x1a0a > 0x0304) is NOT stripped as GREASE,
        // so it becomes the max version (unrecognized -> "00"), unlike real GREASE 0x1a1a.
        let lookalike_sv = custom_hello(
            &[0x1301],
            &[extension(0x002b, &[4, 0x1a, 0x0a, 0x03, 0x04])],
        );
        assert_eq!(parse(&lookalike_sv).unwrap().unwrap().version, "00");
        let real_grease_sv = custom_hello(
            &[0x1301],
            &[extension(0x002b, &[4, 0x1a, 0x1a, 0x03, 0x04])],
        );
        assert_eq!(parse(&real_grease_sv).unwrap().unwrap().version, "13");
    }

    #[rstest]
    #[case::absent(None, "00")]
    #[case::empty(Some(&[][..]), "00")]
    #[case::h2(Some(b"h2".as_slice()), "h2")]
    #[case::http11(Some(b"http/1.1".as_slice()), "h1")]
    #[case::single_alnum(Some(b"a".as_slice()), "aa")]
    #[case::single_non_alnum(Some(&[0xab_u8][..]), "ab")]
    #[case::multi_non_alnum(Some(&[0xab_u8, 0xcd][..]), "ad")]
    #[case::space_and_ascii(Some(&[0x20_u8, 0x61][..]), "21")]
    #[case::ascii_and_space(Some(&[0x61_u8, 0x20][..]), "60")]
    #[case::invalid_utf8(Some(&[0xff_u8, 0xfe][..]), "fe")]
    fn alpn_follows_foxio_ja4_alphanumeric_and_raw_hex_nibble_rules(
        #[case] first_alpn: Option<&[u8]>,
        #[case] expected_code: &str,
    ) {
        let mut extensions = vec![extension(0x002b, &[2, 0x03, 0x04])];
        if let Some(raw) = first_alpn {
            let entry_len = u8::try_from(raw.len()).unwrap();
            let list_len = u16::try_from(1 + raw.len()).unwrap();
            let alpn_data = [&u16s(list_len)[..], &[entry_len], raw].concat();
            extensions.push(extension(0x0010, &alpn_data));
        }
        let parsed = parse(&custom_hello(&[0x1301], &extensions))
            .unwrap()
            .unwrap();
        let ja4_a = parsed.ja4.split('_').next().unwrap();
        assert!(
            ja4_a.ends_with(expected_code),
            "expected ja4_a {ja4_a} to end with {expected_code}"
        );
    }

    #[test]
    fn empty_cipher_or_extension_lists_emit_twelve_zeros_instead_of_sha256_of_empty() {
        // Zero non-GREASE ciphers, zero extensions at all.
        let bare = parse(&custom_hello(&[0x0a0a, 0xfafa], &[]))
            .unwrap()
            .unwrap();
        assert_eq!(bare.ja4, "t12i000000_000000000000_000000000000");
        assert_eq!(bare.ja4_base, "t12i000000_000000000000_000000000000");

        // Non-empty cipher, but extensions contain only GREASE + SNI + ALPN (filtered extension hash input is empty).
        let name = b"localhost";
        let sni = [&u16s(12)[..], &[0], &u16s(9), name].concat();
        let alpn = [&u16s(3)[..], &[2], b"h2"].concat();
        let sni_alpn_only = parse(&custom_hello(
            &[0x1301],
            &[
                extension(0x1a1a, &[]),
                extension(0x0000, &sni),
                extension(0x0010, &alpn),
            ],
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            sni_alpn_only.ja4,
            format!("t12d0102h2_{}_000000000000", sha12("1301"))
        );

        // Resumed handshake where only PSK + SNI + ALPN are present: ja4_base has empty filtered extensions -> 000000000000.
        let psk_only = parse(&custom_hello(
            &[0x1301],
            &[
                extension(0x0000, &sni),
                extension(0x0010, &alpn),
                extension(0x0029, &[0, 0]),
            ],
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            psk_only.ja4,
            format!("t12d0103h2_{}_{}", sha12("1301"), sha12("0029"))
        );
        assert_eq!(
            psk_only.ja4_base,
            format!("t12d0102h2_{}_000000000000", sha12("1301"))
        );
    }

    proptest::proptest! {
        #[test]
        fn any_bytes_parse_or_are_refused_without_a_panic(bytes in proptest::collection::vec(proptest::num::u8::ANY, 0..512)) {
            let _ = parse(&bytes);
        }

        #[test]
        fn a_handshake_cut_anywhere_parses_or_waits_without_a_panic(cut in 0usize..200, tail in proptest::collection::vec(proptest::num::u8::ANY, 0..64)) {
            let mut bytes = hello(0x0a0a, true);
            bytes.truncate(cut.min(bytes.len()));
            bytes.extend(tail);
            let _ = parse(&bytes);
        }
    }
}
