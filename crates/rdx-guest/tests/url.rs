//! A guest link as an app is handed it: the page's own address or the app's scheme, read into
//! where to dial, which link, and whether the person is asked first.

use rdx_guest::{GuestLink, GuestUrl};

/// A link's id and fragment, and the texts it is written as.
struct Written {
    link: GuestLink,
    id: String,
    fragment: String,
}

fn written() -> Written {
    let link = GuestLink::mint().expect("random source");
    let id = link.id().text();
    let fragment = link.fragment().to_string();
    Written { link, id, fragment }
}

/// User information's separator, kept out of the source's text so that it reads as no address.
const AT: char = '@';

/// Every form an app takes, and the address each one dials. A link is dialled over TLS unless
/// its authority is a loopback IP address, where the page and the splice may run without it.
#[test]
fn a_link_or_the_app_scheme_dials_its_authority_at_the_guest_side() {
    let w = written();
    let (id, secret) = (&w.id, &w.fragment);
    for (text, dialled, shown) in [
        (
            format!("https://relay.example.test/g/{id}#{secret}"),
            format!("wss://relay.example.test/g/{id}?side=guest"),
            "relay.example.test",
        ),
        (
            format!("https://Relay.Example.Test:8443/g/{id}#{secret}"),
            format!("wss://relay.example.test:8443/g/{id}?side=guest"),
            "relay.example.test:8443",
        ),
        (
            format!("HTTPS://192.0.2.7/g/{id}#{secret}"),
            format!("wss://192.0.2.7/g/{id}?side=guest"),
            "192.0.2.7",
        ),
        (
            format!("https://[2001:db8::7]:443/g/{id}#{secret}"),
            format!("wss://[2001:db8::7]:443/g/{id}?side=guest"),
            "[2001:db8::7]:443",
        ),
        (
            format!("http://127.0.0.1:8765/g/{id}#{secret}"),
            format!("ws://127.0.0.1:8765/g/{id}?side=guest"),
            "127.0.0.1:8765",
        ),
        (
            format!("http://[::1]:8765/g/{id}#{secret}"),
            format!("ws://[::1]:8765/g/{id}?side=guest"),
            "[::1]:8765",
        ),
        (
            format!("https://127.0.0.1:8765/g/{id}#{secret}"),
            format!("wss://127.0.0.1:8765/g/{id}?side=guest"),
            "127.0.0.1:8765",
        ),
        (
            format!("rdx://guest/relay.example.test/g/{id}#{secret}"),
            format!("wss://relay.example.test/g/{id}?side=guest"),
            "relay.example.test",
        ),
        (
            format!("RDX://Guest/relay.example.test:8443/g/{id}#{secret}"),
            format!("wss://relay.example.test:8443/g/{id}?side=guest"),
            "relay.example.test:8443",
        ),
        (
            format!("rdx://guest/127.0.0.1:8765/g/{id}#{secret}"),
            format!("ws://127.0.0.1:8765/g/{id}?side=guest"),
            "127.0.0.1:8765",
        ),
    ] {
        let url = GuestUrl::parse(&text).unwrap_or_else(|_| panic!("{text}"));
        assert_eq!(url.dial(), dialled, "{text}");
        assert_eq!(url.authority(), shown, "{text}");
        assert_eq!(url.link().id(), w.link.id(), "{text}");
        assert_eq!(url.link().fragment().as_str(), secret, "{text}");
    }
}

/// Anything but exactly those shapes is refused: no user information, no query, no other path,
/// no plain `http` or `ws` to anything but a loopback IP address, and an authority that is a
/// host name, an IPv4 address or a bracketed IPv6 address with at most a port.
#[test]
fn anything_but_a_link_of_that_shape_is_refused() {
    let w = written();
    let (id, secret) = (&w.id, &w.fragment);
    let lower = id.to_ascii_lowercase();
    let short = &secret[..secret.len() - 1];
    let long_label = "a".repeat(64);
    let long_name = format!("{}.test", vec!["a".repeat(60); 5].join("."));
    for text in [
        String::new(),
        format!("https://relay.example.test/g/{id}"),
        format!("https://relay.example.test/g/{id}#"),
        format!("https://relay.example.test/g/{id}#{short}"),
        format!("https://relay.example.test/g/{id}#{secret}A"),
        format!("https://relay.example.test/g/{id}#{secret}#{secret}"),
        format!("https://relay.example.test/g/{lower}#{secret}"),
        format!("https://relay.example.test/g/{id}/#{secret}"),
        format!("https://relay.example.test/g/{id}?side=guest#{secret}"),
        format!("https://relay.example.test/x/g/{id}#{secret}"),
        format!("https://relay.example.test/G/{id}#{secret}"),
        format!("https://relay.example.test//g/{id}#{secret}"),
        format!("https://relay.example.test/g/%41{id}#{secret}"),
        format!("https://user{AT}relay.example.test/g/{id}#{secret}"),
        format!("https://user:pass@127.0.0.1/g/{id}#{secret}"),
        format!("https://127.0.0.1@192.0.2.7/g/{id}#{secret}"),
        format!("https:///g/{id}#{secret}"),
        format!("https://relay.example.test:/g/{id}#{secret}"),
        format!("https://relay.example.test:0/g/{id}#{secret}"),
        format!("https://relay.example.test:65536/g/{id}#{secret}"),
        format!("https://relay.example.test:+443/g/{id}#{secret}"),
        format!("https://relay.example.test:44a/g/{id}#{secret}"),
        format!("https://relay.example.test./g/{id}#{secret}"),
        format!("https://relay..example.test/g/{id}#{secret}"),
        format!("https://-relay.example.test/g/{id}#{secret}"),
        format!("https://relay-.example.test/g/{id}#{secret}"),
        format!("https://relay_1.example.test/g/{id}#{secret}"),
        format!("https://{long_label}.test/g/{id}#{secret}"),
        format!("https://{long_name}/g/{id}#{secret}"),
        format!("https://127.1/g/{id}#{secret}"),
        format!("https://192.0.2.300/g/{id}#{secret}"),
        format!("https://2001:db8::7/g/{id}#{secret}"),
        format!("https://[relay.example.test]/g/{id}#{secret}"),
        format!("https://[2001:db8::7]x/g/{id}#{secret}"),
        format!("https://relay.example.test /g/{id}#{secret}"),
        format!(" https://relay.example.test/g/{id}#{secret}"),
        format!("https://relay.example.test/g/{id}#{secret}\n"),
        format!("http://relay.example.test/g/{id}#{secret}"),
        format!("http://192.0.2.7/g/{id}#{secret}"),
        format!("http://localhost:8765/g/{id}#{secret}"),
        format!("ws://127.0.0.1:8765/g/{id}#{secret}"),
        format!("wss://relay.example.test/g/{id}#{secret}"),
        format!("ftp://127.0.0.1/g/{id}#{secret}"),
        format!("rdx://guest/g/{id}#{secret}"),
        format!("rdx://guest/{id}#{secret}"),
        format!("rdx://pair/relay.example.test/g/{id}#{secret}"),
        format!("rdx:guest/relay.example.test/g/{id}#{secret}"),
        format!("rdx://guest/user{AT}relay.example.test/g/{id}#{secret}"),
        format!("rdx://guest/relay.example.test/g/{id}?x=1#{secret}"),
        format!("rdx://guest//relay.example.test/g/{id}#{secret}"),
        format!("https://relay.example.test/g/{id}#{}", "A".repeat(600)),
    ] {
        assert!(GuestUrl::parse(&text).is_err(), "{text:?}");
    }
}

/// The person is asked before a link opens to anywhere but this build's own relay or this
/// computer. The development channel's relay is `relay.getrdx.io`, or the staging relay a build
/// was compiled with (`RDX_DEVELOPMENT_RELAY`), at any port and in any case; a release build's
/// is the one it was compiled with, or none, so it then asks for every link but a loopback one.
#[test]
fn a_link_is_confirmed_unless_it_goes_to_the_channels_relay_or_this_computer() {
    let w = written();
    let (id, secret) = (&w.id, &w.fragment);
    let own = rdx_protocol::guest::built_in_relay();
    let is_own = |host: &str| own == Some(host);
    let mut cases = vec![
        ("relay.getrdx.io".to_string(), !is_own("relay.getrdx.io")),
        (
            "RELAY.getrdx.io:8443".to_string(),
            !is_own("relay.getrdx.io"),
        ),
        (
            "relay.example.test".to_string(),
            !is_own("relay.example.test"),
        ),
        ("relay.getrdx.io.example.test".to_string(), true),
        ("getrdx.io".to_string(), true),
        ("dl.getrdx.io".to_string(), true),
        ("192.0.2.7".to_string(), true),
        ("127.0.0.1:8765".to_string(), false),
        ("[::1]:8765".to_string(), false),
    ];
    if let Some(own) = own {
        cases.push((own.to_string(), false));
        cases.push((format!("{}:8443", own.to_uppercase()), false));
        cases.push((format!("{own}.example.test"), true));
    }
    for (authority, is_asked) in cases {
        for scheme in ["https://", "rdx://guest/"] {
            let text = format!("{scheme}{authority}/g/{id}#{secret}");
            let url = GuestUrl::parse(&text).unwrap_or_else(|_| panic!("{text}"));
            assert_eq!(url.needs_confirmation(), is_asked, "{text}");
        }
    }
    let local = GuestUrl::parse(&format!("http://127.0.0.1:8765/g/{id}#{secret}")).unwrap();
    assert!(!local.needs_confirmation());
}
