use rstest::rstest;

use super::DomainKeys;

/// Covers: `story:3-48`
#[rstest]
#[case::subdomains_of_one_site("https://www.shop.example.co.uk/a?b#c", "example.co.uk")]
#[case::the_registrable_domain_itself("http://example.com", "example.com")]
#[case::a_port_and_credentials("https://user:secret@Images.Example.COM:8443/x", "example.com")]
#[case::a_trailing_dot("https://www.example.com./", "example.com")]
#[case::a_private_entry("https://alice.github.io/page", "alice.github.io")]
#[case::another_site_on_the_same_private_entry("https://bob.github.io/page", "bob.github.io")]
#[case::a_name_outside_the_list("https://a.shop.test/page", "shop.test")]
#[case::a_public_suffix_alone("https://github.io/", "github.io")]
#[case::an_ipv4_address("http://127.0.0.1:8080/x", "127.0.0.1")]
#[case::an_ipv6_address("http://[::1]:8080/x", "::1")]
#[case::ipv6_spelling("https://user@[2001:0DB8:0::A]:8443/", "2001:0db8:0::a")]
#[case::unicode_host("https://user@Shop.Bücher.Test.:8443/a", "bücher.test")]
#[case::ascii_host("https://shop.xn--bcher-kva.test:443/a", "xn--bcher-kva.test")]
#[case::a_host_without_a_scheme("SHOP.Example.Com.:8000/path", "example.com")]
fn a_domain_key_is_the_registrable_domain_under_the_public_suffix_list(
    #[case] url: &str,
    #[case] key: &str,
) {
    assert_eq!(DomainKeys::default().key(url), key);
}

/// Covers: `story:3-48`, `setting:crawl.domain_keys`
#[rstest]
#[case::a_host_under_an_override("https://alice.github.io/a", "github")]
#[case::the_overridden_name_itself("https://github.io/", "github")]
#[case::the_longest_override_wins("https://api.shop.example.com/a", "api")]
#[case::a_host_beside_the_longest("https://www.shop.example.com/a", "shop")]
#[case::a_name_that_only_ends_alike("https://notgithub.io/", "notgithub.io")]
#[case::a_host_no_override_names("https://example.org/a", "example.org")]
#[case::the_longest_unicode_name("https://user@a.shop.Bücher.Test.:444/", "Shop.Key")]
#[case::the_encoded_name_has_its_own_override("https://a.shop.xn--bcher-kva.test/", "ascii")]
#[case::an_address_before_the_psl("http://[2001:db8::1]:80/", "local")]
fn an_override_gives_the_hosts_at_or_under_its_name_one_key(#[case] url: &str, #[case] key: &str) {
    let keys = DomainKeys::new([
        ("github.io".to_owned(), "github".to_owned()),
        ("Shop.Example.com".to_owned(), "shop".to_owned()),
        ("api.shop.example.com.".to_owned(), "api".to_owned()),
        ("Bücher.Test".to_owned(), "books".to_owned()),
        ("SHOP.Bücher.Test.".to_owned(), "Shop.Key".to_owned()),
        ("xn--bcher-kva.test".to_owned(), "ascii".to_owned()),
        ("2001:DB8::1".to_owned(), "local".to_owned()),
    ]);

    assert_eq!(keys.key(url), key);
}
