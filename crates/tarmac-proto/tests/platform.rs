//! Ports of packages/protocol/src/platform.test.ts (address and token rules; file writing,
//! ownership and permission cases belong to tarmac-sys) plus byte-exact vectors from v3.

use std::collections::HashMap;

use tarmac_proto::*;

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name| map.get(name).cloned()
}

#[test]
fn windows_endpoints_are_per_user_and_data_directory_independent_of_spelling() {
    let pipe = endpoint_path(
        r"C:\Users\Me\AppData\Roaming\Tarmac\m0",
        Platform::Windows,
        "Me",
    )
    .unwrap();
    let hash = pipe.strip_prefix(r"\\.\pipe\tarmac-").unwrap();
    assert_eq!(hash.len(), 32);
    assert!(
        hash.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_eq!(
        endpoint_path(
            "c:/users/me/appdata/roaming/tarmac/m0/",
            Platform::Windows,
            "me"
        )
        .unwrap(),
        pipe
    );
    assert_ne!(
        endpoint_path(
            r"C:\Users\Me\AppData\Roaming\Tarmac\m0",
            Platform::Windows,
            "other"
        )
        .unwrap(),
        pipe
    );
    assert_ne!(
        endpoint_path(
            r"C:\Users\Me\AppData\Roaming\Tarmac\m1",
            Platform::Windows,
            "Me"
        )
        .unwrap(),
        pipe
    );
}

#[test]
fn windows_pipe_names_match_v3_byte_for_byte() {
    // Computed with v3's endpointPath(dir, 'win32', 'Jane Doe').
    let cases = [
        (
            r"C:\Users\Me\AppData\Roaming\Tarmac\m0",
            "d9ad121fab74195e96e6b3975d76e322",
        ),
        (
            "c:/users/me/appdata/roaming/tarmac/m0/",
            "d9ad121fab74195e96e6b3975d76e322",
        ),
        (r"C:\a\..\b\.\c\\d\", "339d956aa4f58c2fdef2302f8773f048"),
        (r"C:\..\..\x", "469147856bdf4eade39f51cb3e29aca6"),
        ("C:/", "f97c7ac4fe9f4bc8be7067a5db834c05"),
        (r"\\server\share\x\..\y", "5273b52573494b3017a734682381eb89"),
        (r"\\server\share", "36229b50fac040d3548e88b501f2d9a7"),
        ("//server/share/dir/", "78c98b6636388b64513c406772db8899"),
        (r"\\?\C:\Tarmac\m0", "b682b50ece12db4a285775a241b1407c"),
        (
            r"C:\Users\Jane Doe\AppData\Roaming\tarmac-app\m0",
            "80f5e15a54b7ff0926d2f279f6b83c33",
        ),
        (r"C:\Users\ÄÖÜ\data", "e574e76c546f086f358b86862cb4843d"),
    ];
    for (dir, hash) in cases {
        assert_eq!(
            endpoint_path(dir, Platform::Windows, "Jane Doe").unwrap(),
            format!(r"\\.\pipe\tarmac-{hash}"),
            "{dir}"
        );
    }
    assert_eq!(
        endpoint_path(r"C:\Data", Platform::Windows, "ÄBC").unwrap(),
        r"\\.\pipe\tarmac-052100224cc215e9022c4893cf09b5f6"
    );
}

#[test]
fn windows_endpoints_need_an_absolute_data_directory() {
    for dir in ["m0", r"C:m0", r"\Users\Me", ""] {
        assert_eq!(
            endpoint_path(dir, Platform::Windows, "Me"),
            Err(EndpointError::RelativeDataDir),
            "{dir}"
        );
    }
}

#[test]
fn the_default_daemon_data_directory_is_electron_user_data_for_tarmac_app_then_m0() {
    assert_eq!(
        default_data_dir(Platform::Linux, env(&[]), "/home/me"),
        "/home/me/.config/tarmac-app/m0"
    );
    assert_eq!(
        default_data_dir(
            Platform::Linux,
            env(&[("XDG_CONFIG_HOME", "/xdg")]),
            "/home/me"
        ),
        "/xdg/tarmac-app/m0"
    );
    assert_eq!(
        default_data_dir(
            Platform::Linux,
            env(&[("XDG_CONFIG_HOME", "relative")]),
            "/home/me"
        ),
        "/home/me/.config/tarmac-app/m0"
    );
    assert_eq!(
        default_data_dir(Platform::Macos, env(&[]), "/Users/me"),
        "/Users/me/Library/Application Support/tarmac-app/m0"
    );
    assert_eq!(
        default_data_dir(
            Platform::Windows,
            env(&[("APPDATA", r"C:\Users\Me\AppData\Roaming")]),
            r"C:\Users\Me"
        ),
        r"C:\Users\Me\AppData\Roaming\tarmac-app\m0"
    );
}

#[test]
fn default_data_directory_edge_cases_match_v3() {
    // Computed with v3's defaultDataDir.
    let cases = [
        (
            Platform::Windows,
            vec![],
            r"C:\Users\Me",
            r"C:\Users\Me\AppData\Roaming\tarmac-app\m0",
        ),
        (
            Platform::Windows,
            vec![("APPDATA", "")],
            r"C:\Users\Me\",
            r"C:\Users\Me\AppData\Roaming\tarmac-app\m0",
        ),
        (
            Platform::Windows,
            vec![("APPDATA", "D:/Roaming/")],
            r"C:\Users\Me",
            r"D:\Roaming\tarmac-app\m0",
        ),
        (
            Platform::Linux,
            vec![("XDG_CONFIG_HOME", "/xdg/")],
            "/home/me/",
            "/xdg/tarmac-app/m0",
        ),
        (
            Platform::Linux,
            vec![("XDG_CONFIG_HOME", "")],
            "/home/me",
            "/home/me/.config/tarmac-app/m0",
        ),
        (
            Platform::Linux,
            vec![("XDG_CONFIG_HOME", "/a/./b/../c")],
            "/home/me",
            "/a/c/tarmac-app/m0",
        ),
        (
            Platform::Macos,
            vec![("XDG_CONFIG_HOME", "/xdg")],
            "/Users/me/",
            "/Users/me/Library/Application Support/tarmac-app/m0",
        ),
    ];
    for (platform, vars, home, expected) in cases {
        assert_eq!(
            default_data_dir(platform, env(&vars), home),
            expected,
            "{platform:?} {vars:?} {home}"
        );
    }
    // TARMAC_DATA_DIR is the App's override, not part of the default.
    assert_eq!(
        default_data_dir(
            Platform::Linux,
            env(&[(DATA_DIR_ENV, "/elsewhere")]),
            "/home/me"
        ),
        "/home/me/.config/tarmac-app/m0"
    );
}

#[test]
fn posix_endpoints_stay_the_data_directory_socket_with_the_sockaddr_length_limit() {
    assert_eq!(
        endpoint_path("/home/me/.config/tarmac-app/m0", Platform::Linux, "me").unwrap(),
        "/home/me/.config/tarmac-app/m0/daemon.sock"
    );
    let long = format!("/{}", "x".repeat(100));
    let error = endpoint_path(&long, Platform::Linux, "me").unwrap_err();
    assert_eq!(error, EndpointError::SocketPathTooLong);
    assert!(error.to_string().contains("at most 100 bytes"));
    // Exactly 100 bytes is allowed; the user plays no part on POSIX.
    let limit = format!("/{}", "x".repeat(87));
    assert_eq!(
        endpoint_path(&limit, Platform::Macos, "anyone").unwrap(),
        format!("{limit}/daemon.sock")
    );
    assert_eq!(
        endpoint_path(&format!("{limit}x"), Platform::Macos, "me"),
        Err(EndpointError::SocketPathTooLong)
    );
    // Normalized like path.join(path.resolve(dir), 'daemon.sock').
    assert_eq!(
        endpoint_path("/home/me/./x/../m0/", Platform::Linux, "me").unwrap(),
        "/home/me/m0/daemon.sock"
    );
    assert_eq!(
        endpoint_path("relative/m0", Platform::Linux, "me"),
        Err(EndpointError::RelativeDataDir)
    );
}

#[test]
fn only_windows_clients_read_and_send_the_daemon_token() {
    // The token file cases of this v3 test (missing file, write, mode 0600, invalid content) are in
    // tarmac-sys; parsing the content is here.
    assert!(token_required(Platform::Windows));
    assert!(!token_required(Platform::Linux));
    assert!(!token_required(Platform::Macos));
    let token = new_token().unwrap();
    assert_eq!(
        parse_token_file(&token_file_contents(&token)),
        Some(token.as_str())
    );
    assert_eq!(parse_token_file("not-a-token\n"), None);
    assert_eq!(parse_token_file(""), None);
    assert_eq!(parse_token_file(&token.to_uppercase()), None);
    assert_eq!(TOKEN_FILE, "daemon.token");
}

#[test]
fn token_comparison_rejects_wrong_lengths_and_types() {
    // Types: a non-string token cannot reach same_token in Rust; on the wire it is a field error.
    let token = new_token().unwrap();
    assert!(valid_token(&token));
    assert!(same_token(&token, &token));
    assert!(!same_token(&token, &new_token().unwrap()));
    assert!(!same_token(&token, &token[1..]));
    assert!(!same_token(&token, ""));
    let auth = br#"{"v":4,"id":"1","type":"auth","token":42}"#;
    assert!(matches!(
        RequestFrame::decode(auth),
        Err(DecodeError::Field { .. })
    ));
}

#[test]
fn tokens_are_64_lowercase_hex_characters() {
    let first = new_token().unwrap();
    assert_eq!(first.len(), 64);
    assert!(valid_token(&first));
    assert_ne!(first, new_token().unwrap());
    assert!(!valid_token(&first[..63]));
    assert!(!valid_token(&format!("{first}0")));
    assert!(!valid_token(&"g".repeat(64)));
    assert!(!valid_token(&"A".repeat(64)));
}
