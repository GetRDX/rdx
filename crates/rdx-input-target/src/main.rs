use std::process::ExitCode;

fn token(args: &[String]) -> Option<i64> {
    match args {
        [flag, value] if flag == "--token" && value.bytes().all(|c| c.is_ascii_digit()) => {
            value.parse::<i64>().ok().filter(|value| *value > 0)
        }
        _ => None,
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let Some(token) = token(&args) else {
        eprintln!("Usage: rdx-input-target --token <positive-int64>");
        return ExitCode::from(2);
    };
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn rdx_input_target_run(token: i64) -> i32;
        }
        ExitCode::from(unsafe { rdx_input_target_run(token) } as u8)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = token;
        eprintln!("RDX input verification target is unsupported on this platform.");
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::token;

    #[test]
    fn token_requires_positive_decimal_int64_and_exact_arguments() {
        for value in ["0", "-1", "+1", "", "1.0", "9223372036854775808"] {
            assert_eq!(token(&["--token".into(), value.into()]), None);
        }
        assert_eq!(token(&["--token".into(), "42".into()]), Some(42));
        assert_eq!(
            token(&["--token".into(), "9223372036854775807".into()]),
            Some(i64::MAX)
        );
        assert_eq!(token(&[]), None);
        assert_eq!(token(&["--token".into(), "1".into(), "extra".into()]), None);
    }
}
