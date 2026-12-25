//! How tmux commands are written: a guarded command line for `if-shell`, with every
//! argument octal-escaped so no title or path is ever parsed as tmux syntax. Ported from
//! `encodeTmuxCommand` and `socketGuardFormat` (`tmuxRpcV2.ts`).

use crate::error::HelperError;
use crate::server::{ServerIdentity, LIFETIME_OPTION, NONCE_OPTION};

/// One tmux command line: each argument double-quoted, every byte written as `\ooo`.
pub fn encode_tmux_command(args: &[&str]) -> Result<String, HelperError> {
    if args.is_empty() {
        return Err(invalid("The guarded tmux command is empty"));
    }
    let mut encoded = Vec::with_capacity(args.len());
    for argument in args {
        if argument.contains('\0') {
            return Err(invalid("The guarded tmux command contains a null byte"));
        }
        let escaped: String = argument
            .bytes()
            .map(|byte| format!("\\{byte:03o}"))
            .collect();
        encoded.push(format!("\"{escaped}\""));
    }
    Ok(encoded.join(" "))
}

fn invalid(message: &str) -> HelperError {
    HelperError::fatal("tmux_command_invalid", message)
}

/// The `if-shell -F` condition that holds only on the server whose options still carry
/// `identity`'s lifetime and nonce.
pub fn server_guard_format(identity: &ServerIdentity) -> String {
    format!(
        "#{{&&:#{{==:#{{{LIFETIME_OPTION}}},{}}},#{{==:#{{{NONCE_OPTION}}},{}}}}}",
        identity.lifetime, identity.nonce
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_of_every_argument_is_escaped_inside_quotes() {
        assert_eq!(
            encode_tmux_command(&["rename-window", "a b"]).unwrap(),
            "\"\\162\\145\\156\\141\\155\\145\\055\\167\\151\\156\\144\\157\\167\" \"\\141\\040\\142\""
        );
        assert_eq!(encode_tmux_command(&["é"]).unwrap(), "\"\\303\\251\"");
        assert_eq!(encode_tmux_command(&[""]).unwrap(), "\"\"");
    }

    #[test]
    fn an_empty_command_or_a_nul_byte_is_refused() {
        assert_eq!(
            encode_tmux_command(&[]).unwrap_err().code,
            "tmux_command_invalid"
        );
        assert_eq!(
            encode_tmux_command(&["a\0b"]).unwrap_err().code,
            "tmux_command_invalid"
        );
    }

    #[test]
    fn the_guard_compares_both_server_options() {
        let identity = ServerIdentity {
            path: "/tmp/tmux-1/default".into(),
            device: 1,
            inode: 2,
            generation: "3".into(),
            lifetime: "L".repeat(43),
            nonce: "N".repeat(43),
        };
        assert_eq!(
            server_guard_format(&identity),
            format!(
                "#{{&&:#{{==:#{{@stdio_v2_server_lifetime}},{}}},#{{==:#{{@stdio_v2_server_nonce}},{}}}}}",
                "L".repeat(43),
                "N".repeat(43)
            )
        );
    }
}
