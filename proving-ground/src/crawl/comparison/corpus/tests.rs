use sha2::{Digest, Sha256};

use super::*;

const SEED: u64 = 4168;

/// The SHA-256 of the first [`HASHED_PAGES`] pages of every family and of
/// their answers at [`SEED`]: one value on every OS, since the corpus is
/// drawn from the seed alone (ADR 0063). A change of the generator changes
/// it, and that change is the corpus's, made on purpose.
const CORPUS_SHA256: &str = "12461285610b8d0c3487227bcfd3d3b2d0f0d1c37ffda0278e1643453e94a6c1";
const HASHED_PAGES: u64 = 8;

#[test]
fn the_corpus_and_its_answers_are_the_same_bytes_for_a_seed() {
    let mut hasher = Sha256::new();
    for template in TEMPLATES {
        for page in 1..=HASHED_PAGES {
            hasher.update(page_html(SEED, template, page).as_bytes());
        }
    }
    let answers = answers(SEED, &HASHED_PAGES.to_string()).expect("a page count answers");
    hasher.update(
        serde_json::to_string(&answers)
            .expect("answers serialize")
            .as_bytes(),
    );
    let mut digest = String::with_capacity(64);
    for byte in hasher.finalize() {
        let _ = write!(digest, "{byte:02x}");
    }
    assert_eq!(digest, CORPUS_SHA256);
}

#[test]
fn every_answer_is_text_its_page_holds() {
    let answers = answers(SEED, "12").expect("a page count answers");
    assert_eq!(answers.pages.len(), 5 * 12);
    for answer in &answers.pages {
        let (template, page) = answer
            .path
            .strip_prefix("/corpus/")
            .and_then(|rest| rest.split_once('/'))
            .expect("a corpus path");
        assert_eq!(template, answer.template);
        let html = page_html(
            SEED,
            Template::named(template).expect("a family"),
            page.parse().expect("a page number"),
        );
        assert!(html.contains(&format!("<title>{} - {SITE}</title>", answer.title)));
        assert!(
            !answer.blocks.is_empty(),
            "{} has main content",
            answer.path
        );
        assert_eq!(
            answer.blocks[0].text, answer.title,
            "{} opens with its headline",
            answer.path
        );
        for text in answer
            .blocks
            .iter()
            .map(|block| &block.text)
            .chain(&answer.boilerplate)
        {
            assert!(
                html.contains(text.as_str()),
                "{} holds {text:?}",
                answer.path
            );
        }
    }
}

#[test]
fn main_content_and_boilerplate_share_no_word() {
    let content: std::collections::BTreeSet<String> = ADJECTIVES
        .iter()
        .chain(&NOUNS)
        .chain(&VERBS)
        .chain(&ENDINGS)
        .flat_map(|text| text.split(' '))
        .map(str::to_lowercase)
        .collect();
    for text in CHROME {
        for word in text.split(' ').map(str::to_lowercase) {
            assert!(!content.contains(&word), "{word:?} is in both lexicons");
        }
    }
}

#[test]
fn the_families_differ_in_structure() {
    let main_of = |template| page_html(SEED, template, 3).contains("<main>");
    assert!(main_of(Template::Editorial));
    assert!(main_of(Template::Forum));
    assert!(!main_of(Template::Adversarial));
    assert!(page_html(SEED, Template::Docs, 1).contains("<pre><code>"));
    assert!(page_html(SEED, Template::Product, 1).contains("<table class=\"specs\">"));
    let stub = answers(SEED, "4").expect("answers").pages[5 * 4 - 1].clone();
    assert_eq!(stub.path, "/corpus/adversarial/4");
    assert_eq!(
        stub.blocks.len(),
        2,
        "a stub is its headline and one paragraph"
    );
}

#[test]
fn the_host_answers_its_paths_and_refuses_others() {
    let status = |path: &str| respond(SEED, path).status.as_u16();
    assert_eq!(status("/corpus/editorial/1"), 200);
    assert_eq!(status("/corpus/adversarial/1000"), 200);
    assert_eq!(status("/corpus/index/3"), 200);
    assert_eq!(status("/robots.txt"), 200);
    assert_eq!(status("/corpus/private"), 200);
    for path in [
        "/corpus/editorial/0",
        "/corpus/editorial/01",
        "/corpus/editorial/1001",
        "/corpus/recipes/1",
        "/corpus/editorial",
        "/sites/10/1",
    ] {
        assert_eq!(status(path), 404, "{path}");
    }
    assert!(answers(SEED, "1001").is_none());
    let index = String::from_utf8(respond(SEED, "/corpus/index/2").body.to_vec()).expect("UTF-8");
    assert!(index.contains("href=\"/corpus/forum/2\""));
    assert!(index.contains("href=\"/corpus/private\""));
    assert!(!index.contains("href=\"/corpus/forum/3\""));
}
