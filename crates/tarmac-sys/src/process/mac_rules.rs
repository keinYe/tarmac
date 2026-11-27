//! Platform-neutral rules of the macOS process table, unit-tested on every host.

/// Parses a `KERN_PROCARGS2` buffer: a native-endian `argc`, the executable path, NUL padding,
/// then `argc` NUL-terminated arguments (followed by the environment, which is ignored).
pub(crate) fn parse_procargs2(buffer: &[u8]) -> Option<Vec<String>> {
    let argc = i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?);
    let argc = usize::try_from(argc).ok().filter(|&argc| argc > 0)?;
    let rest = &buffer[4..];
    let path_end = rest.iter().position(|&byte| byte == 0)?;
    let rest = &rest[path_end..];
    let start = rest.iter().position(|&byte| byte != 0)?;
    let argv: Vec<String> = rest[start..]
        .split(|&byte| byte == 0)
        .take(argc)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    (argv.len() == argc).then_some(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(argc: i32, body: &[u8]) -> Vec<u8> {
        let mut buffer = argc.to_ne_bytes().to_vec();
        buffer.extend_from_slice(body);
        buffer
    }

    #[test]
    fn procargs2_yields_argv_and_skips_path_padding_and_environment() {
        let body = b"/Applications/CLI Tools/node\0\0\0\0node\0/Applications/CLI Tools/@openai/codex/bin/codex.js\0-p\0HOME=/Users/me\0";
        assert_eq!(
            parse_procargs2(&buffer(3, body)),
            Some(vec![
                "node".into(),
                "/Applications/CLI Tools/@openai/codex/bin/codex.js".into(),
                "-p".into()
            ])
        );
        // An empty argument is kept in place.
        assert_eq!(
            parse_procargs2(&buffer(2, b"/bin/sh\0sh\0\0x\0")),
            Some(vec!["sh".into(), String::new()])
        );
    }

    #[test]
    fn procargs2_rejects_truncated_or_invalid_buffers() {
        assert_eq!(parse_procargs2(b""), None);
        assert_eq!(parse_procargs2(&buffer(0, b"/bin/sh\0sh\0")), None);
        assert_eq!(parse_procargs2(&buffer(-1, b"/bin/sh\0sh\0")), None);
        assert_eq!(
            parse_procargs2(&buffer(1, b"/bin/sh")),
            None,
            "unterminated path"
        );
        assert_eq!(
            parse_procargs2(&buffer(1, b"/bin/sh\0\0\0")),
            None,
            "no arguments"
        );
        assert_eq!(
            parse_procargs2(&buffer(3, b"/bin/sh\0sh\0-c")),
            None,
            "fewer arguments than argc"
        );
    }
}
