//! Static lookup tables and lexical helpers for the clean-room RTF parser.

use encoding_rs::{
    BIG5, EUC_KR, Encoding, GBK, IBM866, ISO_8859_2, ISO_8859_5, ISO_8859_7, ISO_8859_15,
    MACINTOSH, SHIFT_JIS, UTF_8, WINDOWS_874, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252,
    WINDOWS_1253, WINDOWS_1254, WINDOWS_1255, WINDOWS_1256, WINDOWS_1257, WINDOWS_1258,
};

use crate::bounded_io::unreadable_document_error;
use crate::convert_error::ConvertError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InfoField {
    Title,
    Author,
    Subject,
    Description,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RtfDest {
    Body,
    Skip,
    Stylesheet,
    StyleEntry,
    Info,
    InfoText(InfoField),
}

pub(super) fn skip_ascii_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

pub(super) fn starts_with_rtf_header(bytes: &[u8]) -> bool {
    let Some(rest) = bytes.strip_prefix(b"{\\rtf") else {
        return false;
    };
    rest.first().is_none_or(|&b| {
        b.is_ascii_digit() || matches!(b, b'\\' | b' ' | b'\t' | b'\r' | b'\n' | b'{' | b'}')
    })
}

pub(super) fn decode_hex_nibble(byte: u8) -> Result<u8, ConvertError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        other => Err(unreadable_document_error(format!(
            "RTF hex escape contains invalid hex digit 0x{other:02X}"
        ))),
    }
}

pub(super) fn destination_for_word(word: &[u8]) -> Option<RtfDest> {
    if matches!(word.strip_prefix(b"header"), Some(b"" | b"l" | b"r" | b"f"))
        || matches!(word.strip_prefix(b"footer"), Some(b"" | b"l" | b"r" | b"f"))
    {
        return Some(RtfDest::Skip);
    }
    match word {
        b"stylesheet" => Some(RtfDest::Stylesheet),
        b"info" => Some(RtfDest::Info),
        b"fonttbl"
        | b"colortbl"
        | b"pict"
        | b"object"
        | b"objdata"
        | b"objclass"
        | b"fldinst"
        | b"themedata"
        | b"colorschememapping"
        | b"datastore"
        | b"latentstyles"
        | b"listtable"
        | b"listoverridetable"
        | b"revtbl"
        | b"rsidtbl"
        | b"xe"
        | b"tc"
        | b"rxe"
        | b"bkmkstart"
        | b"bkmkend"
        | b"mmathPr"
        | b"generator"
        | b"xmlnstbl" => Some(RtfDest::Skip),
        _ => None,
    }
}

pub(super) fn info_field_for_word(word: &[u8]) -> Option<InfoField> {
    match word {
        b"title" => Some(InfoField::Title),
        b"author" => Some(InfoField::Author),
        b"subject" => Some(InfoField::Subject),
        b"doccomm" => Some(InfoField::Description),
        _ => None,
    }
}

pub(super) fn codepage_to_encoding(cp: i64) -> Option<&'static Encoding> {
    match cp {
        0 | 1252 | 28591 => Some(WINDOWS_1252),
        65001 => Some(UTF_8),
        1250 => Some(WINDOWS_1250),
        1251 => Some(WINDOWS_1251),
        1253 => Some(WINDOWS_1253),
        1254 | 28599 => Some(WINDOWS_1254),
        1255 => Some(WINDOWS_1255),
        1256 => Some(WINDOWS_1256),
        1257 => Some(WINDOWS_1257),
        1258 => Some(WINDOWS_1258),
        874 => Some(WINDOWS_874),
        932 => Some(SHIFT_JIS),
        936 => Some(GBK),
        949 => Some(EUC_KR),
        950 => Some(BIG5),
        866 => Some(IBM866),
        10000 => Some(MACINTOSH),
        28592 => Some(ISO_8859_2),
        28595 => Some(ISO_8859_5),
        28597 => Some(ISO_8859_7),
        28605 => Some(ISO_8859_15),
        _ => None,
    }
}
