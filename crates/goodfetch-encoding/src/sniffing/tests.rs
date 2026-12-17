//! Unit tests for bounded MIME sniffing (`goodfetch-encoding`).

use rstest::rstest;

use super::sniff;

const ZIP_HEADER: &[u8] = b"PK\x03\x04\x14\x00\x00\x00";
const OLE_HEADER: &[u8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";

#[rstest]
#[case::cjk_zip(ZIP_HEADER, "文档.zip", "application/zip")]
#[case::accented_zip(ZIP_HEADER, "café.zip", "application/zip")]
#[case::cjk_no_ext(ZIP_HEADER, "日本語", "application/zip")]
#[case::cjk_docx(
    ZIP_HEADER,
    "文档.docx",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
)]
#[case::cjk_uppercase_docx(
    ZIP_HEADER,
    "文档.DOCX",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
)]
#[case::cjk_ole_unknown(OLE_HEADER, "文档.bin", "application/octet-stream")]
#[case::cjk_ole_doc(OLE_HEADER, "文档.doc", "application/msword")]
#[case::accented_ole_xls(OLE_HEADER, "café.XLS", "application/vnd.ms-excel")]
fn sniff_handles_non_ascii_filenames_without_panicking(
    #[case] body: &[u8],
    #[case] path: &str,
    #[case] expected: &str,
) {
    assert_eq!(sniff(body, path), expected);
}
