use rdx_ops::tailscale_policy::{
    self, ApplyReport, ApplyStatus, CheckReport, Client, CredentialSource, DiffReport,
    GitOpsStatus, PolicyAction, PolicyError, PolicySpec, ADMIN_ACLS_URL,
    ADMIN_TRUST_CREDENTIALS_URL, DEFAULT_TAILNET, ENV_API_KEY, ENV_OAUTH_CLIENT_ID,
    ENV_OAUTH_CLIENT_SECRET,
};
use serde_json::json;
use std::io::{self, BufRead, IsTerminal, Write};

pub const USAGE: &str = "\
Manage the tailnet policy file for RDX grants via Tailscale Control Plane API v2.

Usage:
  rdx tailscale policy check [--tailnet <id>] [--token-stdin] [--json]
  rdx tailscale policy diff [--all] [--src <item>...] [--dst <item>...]
                            [--mode view|control]... [--feature clipboard|audio|mic|mcp]...
                            [--delegated] [--preview-user <email>]
                            [--tailnet <id>] [--token-stdin] [--json]
  rdx tailscale policy apply [--all] [--src <item>...] [--dst <item>...]
                             [--mode view|control]... [--feature clipboard|audio|mic|mcp]...
                             [--delegated] [--yes]
                             [--tailnet <id>] [--token-stdin] [--json]

Authentication (never pass credentials as CLI arguments; never persisted to disk):
  1. Scoped OAuth Client (recommended):
       TAILSCALE_OAUTH_CLIENT_ID
       TAILSCALE_OAUTH_CLIENT_SECRET
     Required Tailscale trust-credential scopes:
       apply:      policy_file, devices:core:read, devices:posture_attributes
       check/diff: policy_file:read, devices:core:read, devices:posture_attributes:read
     Create OAuth clients at:
       https://login.tailscale.com/admin/settings/trust-credentials
  2. Personal API access token:
       TAILSCALE_API_KEY   or   --token-stdin (reads a single token line from stdin)

Notes:
  - Default --tailnet is '-' (targets the credential's own tailnet).
  - Existing comments and formatting in HuJSON policies are preserved.
  - Optimistic locking (ETag + If-Match) prevents overwriting concurrent edits.
  - If GitOps (aclsExternallyManagedOn) is enabled, apply refuses remote writes
    and outputs the ready-to-commit HuJSON snippet and diff instead.
  - Admin Console policy editor: https://login.tailscale.com/admin/acls
";

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedCommand {
    Help,
    Execute(PolicyCommand),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PolicyCommand {
    action: PolicyAction,
    spec: PolicySpec,
    tailnet: String,
    token_stdin: bool,
    json: bool,
    preview_user: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliError {
    code: i32,
    message: String,
    json: bool,
}

pub fn run(args: &[String]) -> i32 {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    run_with_streams(args, &mut stdout, &mut stderr)
}

fn run_with_streams(args: &[String], out: &mut impl Write, err: &mut impl Write) -> i32 {
    match parse_args(args) {
        Ok(ParsedCommand::Help) => {
            let _ = write!(out, "{USAGE}");
            0
        }
        Ok(ParsedCommand::Execute(cmd)) => execute_command(cmd, out, err),
        Err(cli_err) => {
            emit_error(&cli_err.message, cli_err.json, out, err);
            cli_err.code
        }
    }
}

fn check_forbidden_secret_flag(arg: &str) -> Option<&'static str> {
    let lower = arg.to_ascii_lowercase();
    let forbidden = [
        "--token",
        "--api-key",
        "--apikey",
        "--secret",
        "--client-secret",
        "--oauth-secret",
    ];
    for flag in forbidden {
        if lower == flag || lower.starts_with(&format!("{flag}=")) {
            return Some(flag);
        }
    }
    None
}

fn parse_args(args: &[String]) -> Result<ParsedCommand, CliError> {
    let wants_json = args.iter().any(|a| a == "--json");

    for arg in args {
        if let Some(flag) = check_forbidden_secret_flag(arg) {
            return Err(CliError {
                code: 2,
                message: format!(
                    "Refusing '{flag}': never pass Tailscale credentials in CLI arguments (they leak into process listings and shell history). Set {ENV_OAUTH_CLIENT_ID} and {ENV_OAUTH_CLIENT_SECRET}, set {ENV_API_KEY}, or pass --token-stdin."
                ),
                json: wants_json,
            });
        }
    }

    let Some(first) = args.first().map(String::as_str) else {
        return Err(CliError {
            code: 2,
            message: format!("Missing subcommand. Run 'rdx tailscale policy --help'.\n\n{USAGE}"),
            json: false,
        });
    };

    if matches!(first, "-h" | "--help" | "help") {
        return Ok(ParsedCommand::Help);
    }

    let rest = &args[1..];
    if rest.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        return Ok(ParsedCommand::Help);
    }

    let base_action = match first {
        "check" => PolicyAction::Check,
        "diff" => PolicyAction::Diff,
        "apply" => PolicyAction::Apply { yes: false },
        other => {
            return Err(CliError {
                code: 2,
                message: format!(
                    "Unknown tailscale policy subcommand '{other}'. Expected check, diff, or apply."
                ),
                json: wants_json,
            });
        }
    };

    let mut spec = PolicySpec::default();
    let mut tailnet = DEFAULT_TAILNET.to_string();
    let mut token_stdin = false;
    let mut json = false;
    let mut yes = false;
    let mut preview_user: Option<String> = None;

    let mut idx = 0usize;
    while idx < rest.len() {
        let arg = rest[idx].as_str();
        let (flag, inline_val) = split_flag(arg);

        match flag {
            "--tailnet" => {
                let val = take_value(flag, inline_val, rest, &mut idx, wants_json)?;
                tailnet = val;
            }
            "--token-stdin" => {
                reject_inline(flag, inline_val, wants_json)?;
                token_stdin = true;
            }
            "--json" => {
                reject_inline(flag, inline_val, wants_json)?;
                json = true;
            }
            "--all" => {
                ensure_not_check(base_action, flag, wants_json)?;
                reject_inline(flag, inline_val, wants_json)?;
                spec.all = true;
            }
            "--src" => {
                ensure_not_check(base_action, flag, wants_json)?;
                let val = take_value(flag, inline_val, rest, &mut idx, wants_json)?;
                spec.src.push(val);
            }
            "--dst" => {
                ensure_not_check(base_action, flag, wants_json)?;
                let val = take_value(flag, inline_val, rest, &mut idx, wants_json)?;
                spec.dst.push(val);
            }
            "--mode" => {
                ensure_not_check(base_action, flag, wants_json)?;
                let val = take_value(flag, inline_val, rest, &mut idx, wants_json)?;
                for part in val.split(',') {
                    spec.modes.push(part.trim().to_string());
                }
            }
            "--feature" | "--features" => {
                ensure_not_check(base_action, flag, wants_json)?;
                let val = take_value(flag, inline_val, rest, &mut idx, wants_json)?;
                for part in val.split(',') {
                    spec.features.push(part.trim().to_string());
                }
            }
            "--delegated" => {
                ensure_not_check(base_action, flag, wants_json)?;
                reject_inline(flag, inline_val, wants_json)?;
                spec.delegated = true;
            }
            "--preview-user" => {
                if !matches!(base_action, PolicyAction::Diff) {
                    return Err(CliError {
                        code: 2,
                        message: "--preview-user is only supported with 'diff'.".to_string(),
                        json: wants_json,
                    });
                }
                let val = take_value(flag, inline_val, rest, &mut idx, wants_json)?;
                preview_user = Some(val);
            }
            "--yes" | "-y" => {
                if !matches!(base_action, PolicyAction::Apply { .. }) {
                    return Err(CliError {
                        code: 2,
                        message: format!("'{flag}' is only supported with 'apply'."),
                        json: wants_json,
                    });
                }
                reject_inline(flag, inline_val, wants_json)?;
                yes = true;
            }
            other => {
                return Err(CliError {
                    code: 2,
                    message: format!(
                        "Unknown argument '{other}'. Run 'rdx tailscale policy --help'."
                    ),
                    json: wants_json,
                });
            }
        }
        idx += 1;
    }

    let action = match base_action {
        PolicyAction::Check => PolicyAction::Check,
        PolicyAction::Diff => PolicyAction::Diff,
        PolicyAction::Apply { .. } => PolicyAction::Apply { yes },
    };

    if matches!(action, PolicyAction::Diff | PolicyAction::Apply { .. }) {
        if let Err(err) = tailscale_policy::render_grant_snippet(&spec) {
            return Err(CliError {
                code: 2,
                message: err.to_string(),
                json,
            });
        }
    }

    Ok(ParsedCommand::Execute(PolicyCommand {
        action,
        spec,
        tailnet,
        token_stdin,
        json,
        preview_user,
    }))
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        if let Some((flag, value)) = arg.split_once('=') {
            return (flag, Some(value));
        }
    }
    (arg, None)
}

fn reject_inline(flag: &str, inline_val: Option<&str>, json: bool) -> Result<(), CliError> {
    if inline_val.is_some() {
        return Err(CliError {
            code: 2,
            message: format!("Flag '{flag}' does not take a value."),
            json,
        });
    }
    Ok(())
}

fn ensure_not_check(action: PolicyAction, flag: &str, json: bool) -> Result<(), CliError> {
    if matches!(action, PolicyAction::Check) {
        return Err(CliError {
            code: 2,
            message: format!("Flag '{flag}' is not valid with 'check'."),
            json,
        });
    }
    Ok(())
}

fn take_value(
    flag: &str,
    inline_val: Option<&str>,
    rest: &[String],
    idx: &mut usize,
    json: bool,
) -> Result<String, CliError> {
    if let Some(val) = inline_val {
        if val.is_empty() {
            return Err(CliError {
                code: 2,
                message: format!("Flag '{flag}' requires a non-empty value."),
                json,
            });
        }
        return Ok(val.to_string());
    }
    let Some(next) = rest.get(*idx + 1) else {
        return Err(CliError {
            code: 2,
            message: format!("Flag '{flag}' requires a value."),
            json,
        });
    };
    *idx += 1;
    Ok(next.clone())
}

fn execute_command(cmd: PolicyCommand, out: &mut impl Write, err: &mut impl Write) -> i32 {
    let credentials = if cmd.token_stdin {
        let stdin = io::stdin();
        let mut locked = stdin.lock();
        CredentialSource::from_stdin(&mut locked)
    } else {
        CredentialSource::from_env()
    };

    let credentials = match credentials {
        Ok(c) => c,
        Err(error) => {
            emit_error(&error.to_string(), cmd.json, out, err);
            return 1;
        }
    };

    let client = match Client::new(&cmd.tailnet, credentials) {
        Ok(c) => c,
        Err(error) => {
            emit_error(&error.to_string(), cmd.json, out, err);
            return 1;
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            emit_error(
                &format!("Could not start async runtime: {error}"),
                cmd.json,
                out,
                err,
            );
            return 1;
        }
    };

    match cmd.action {
        PolicyAction::Check => match runtime.block_on(tailscale_policy::run_check(&client)) {
            Ok(report) => {
                render_check(&report, cmd.json, out);
                0
            }
            Err(error) => {
                emit_policy_error(&error, cmd.json, out, err);
                1
            }
        },
        PolicyAction::Diff => match runtime.block_on(tailscale_policy::run_diff(
            &client,
            &cmd.spec,
            cmd.preview_user.as_deref(),
        )) {
            Ok(report) => {
                render_diff(&report, cmd.json, out);
                0
            }
            Err(error) => {
                emit_policy_error(&error, cmd.json, out, err);
                1
            }
        },
        PolicyAction::Apply { yes } => {
            match runtime.block_on(tailscale_policy::run_apply(&client, &cmd.spec, yes)) {
                Ok(report) => handle_apply_report(report, &client, &runtime, &cmd, out, err),
                Err(error) => {
                    emit_policy_error(&error, cmd.json, out, err);
                    1
                }
            }
        }
    }
}

fn handle_apply_report(
    report: ApplyReport,
    client: &Client,
    runtime: &tokio::runtime::Runtime,
    cmd: &PolicyCommand,
    out: &mut impl Write,
    err: &mut impl Write,
) -> i32 {
    match report.status {
        ApplyStatus::AlreadyPresent | ApplyStatus::Applied => {
            render_apply(&report, cmd.json, out);
            0
        }
        ApplyStatus::BlockedByGitOps => {
            render_apply(&report, cmd.json, out);
            1
        }
        ApplyStatus::NeedsConfirmation => {
            if cmd.json {
                render_apply(&report, true, out);
                return 2;
            }
            let _ = writeln!(out, "Proposed Tailscale policy diff:\n");
            let _ = write!(out, "{}", report.unified_diff);
            let _ = writeln!(out, "\nValidation: OK");

            if cmd.token_stdin {
                let _ = writeln!(
                    err,
                    "Confirmation required. Re-run with --yes when reading credentials via --token-stdin."
                );
                return 2;
            }
            if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                let _ = writeln!(
                    err,
                    "Confirmation required on a non-interactive terminal. Re-run with --yes to apply."
                );
                return 2;
            }

            let Some(etag) = report.previous_etag.as_deref() else {
                emit_error(
                    "Tailscale API did not return an ETag header; refusing unsafe policy overwrite.",
                    false,
                    out,
                    err,
                );
                return 1;
            };

            let _ = write!(out, "Apply this policy change to Tailscale? [y/N]: ");
            let _ = out.flush();
            let mut answer = String::new();
            let stdin = io::stdin();
            if stdin.lock().read_line(&mut answer).is_err() {
                let _ = writeln!(err, "Aborted. Could not read confirmation.");
                return 1;
            }
            let confirmed = matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
            if !confirmed {
                let _ = writeln!(out, "Aborted. No changes were written.");
                return 1;
            }

            match runtime.block_on(tailscale_policy::commit_validated_acl(
                client,
                &report.proposed_hujson,
                etag,
            )) {
                Ok(saved) => {
                    let final_report = ApplyReport {
                        status: ApplyStatus::Applied,
                        new_etag: saved.etag,
                        ..report
                    };
                    render_apply(&final_report, false, out);
                    0
                }
                Err(PolicyError::GitOpsManaged { external_link, .. }) => {
                    let final_report = ApplyReport {
                        status: ApplyStatus::BlockedByGitOps,
                        gitops: GitOpsStatus::Enabled { external_link },
                        ..report
                    };
                    render_apply(&final_report, false, out);
                    1
                }
                Err(error) => {
                    emit_policy_error(&error, false, out, err);
                    1
                }
            }
        }
    }
}

fn render_check(report: &CheckReport, as_json: bool, out: &mut impl Write) {
    if as_json {
        if let Ok(text) = serde_json::to_string_pretty(report) {
            let _ = writeln!(out, "{text}");
        }
        return;
    }
    let _ = writeln!(out, "Tailnet: {}", report.tailnet);
    if let Some(etag) = &report.etag {
        let _ = writeln!(out, "Policy ETag: {etag}");
    }
    let _ = writeln!(out, "GitOps: {}", format_gitops(&report.gitops));
    let _ = writeln!(
        out,
        "Grants: {} total, {} RDX grant(s)",
        report.total_grants,
        report.rdx_grants.len()
    );
    if report.rdx_grants.is_empty() {
        let _ = writeln!(
            out,
            "\nNo getrdx.io/cap/rdx grants found. Preview the recommended grant with:"
        );
        let _ = writeln!(out, "  rdx tailscale policy diff --all");
        let _ = writeln!(out, "Or edit manually at: {ADMIN_ACLS_URL}");
    } else {
        for grant in &report.rdx_grants {
            let posture = if grant.has_src_posture {
                " [srcPosture]"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  #{} src=[{}] -> dst=[{}] ({}){}",
                grant.index + 1,
                grant.src.join(", "),
                grant.dst.join(", "),
                grant.mode_summary,
                posture
            );
        }
    }
}

fn render_diff(report: &DiffReport, as_json: bool, out: &mut impl Write) {
    if as_json {
        if let Ok(text) = serde_json::to_string_pretty(report) {
            let _ = writeln!(out, "{text}");
        }
        return;
    }
    let _ = writeln!(out, "Tailnet: {}", report.tailnet);
    let _ = writeln!(out, "GitOps: {}", format_gitops(&report.gitops));
    if report.already_present {
        let _ = writeln!(out, "Policy already contains a matching RDX grant.");
    } else {
        let _ = writeln!(out, "\n{}", report.unified_diff);
        let _ = writeln!(out, "Validation: OK");
    }
    if let Some(preview) = &report.preview {
        let _ = writeln!(
            out,
            "Preview ({} = {}): {} matching rule(s)",
            preview.preview_type,
            preview.preview_for,
            preview.matches.len()
        );
        for m in &preview.matches {
            let kind = if m.via_grant { "grant" } else { "acl" };
            let line = m
                .line_number
                .map(|n| format!("line {n}"))
                .unwrap_or_else(|| "line ?".to_string());
            let _ = writeln!(
                out,
                "  [{kind}, {line}] users=[{}] ports=[{}]",
                m.users.join(", "),
                m.ports.join(", ")
            );
        }
    }
}

fn render_apply(report: &ApplyReport, as_json: bool, out: &mut impl Write) {
    if as_json {
        if let Ok(text) = serde_json::to_string_pretty(report) {
            let _ = writeln!(out, "{text}");
        }
        return;
    }
    match report.status {
        ApplyStatus::AlreadyPresent => {
            let _ = writeln!(
                out,
                "Policy already contains a matching RDX grant. No changes were written."
            );
        }
        ApplyStatus::Applied => {
            let _ = writeln!(out, "Applied RDX grant to tailnet '{}'.", report.tailnet);
            if let Some(etag) = &report.new_etag {
                let _ = writeln!(out, "New policy ETag: {etag}");
            }
        }
        ApplyStatus::BlockedByGitOps => {
            let _ = writeln!(
                out,
                "Refused remote write: tailnet policy is externally managed via GitOps."
            );
            if let GitOpsStatus::Enabled {
                external_link: Some(link),
            } = &report.gitops
            {
                let _ = writeln!(out, "External policy repository: {link}");
            }
            let _ = writeln!(
                out,
                "\nCommit the following grant into your policy repository:\n\n{}\n",
                report.grant_snippet
            );
            if !report.unified_diff.is_empty() {
                let _ = writeln!(out, "Unified diff:\n{}", report.unified_diff);
            }
        }
        ApplyStatus::NeedsConfirmation => {
            let _ = writeln!(out, "Confirmation required. Re-run with --yes to apply.");
        }
    }
}

fn format_gitops(status: &GitOpsStatus) -> String {
    match status {
        GitOpsStatus::Disabled => "disabled".to_string(),
        GitOpsStatus::Enabled {
            external_link: Some(link),
        } => format!("enabled ({link})"),
        GitOpsStatus::Enabled {
            external_link: None,
        } => "enabled".to_string(),
        GitOpsStatus::Unknown => "unknown (settings scope unavailable)".to_string(),
    }
}

fn emit_policy_error(
    error: &PolicyError,
    as_json: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) {
    let mut message = error.to_string();
    if matches!(error, PolicyError::MissingCredentials(_)) {
        message.push_str(&format!(
            "\nCreate a scoped OAuth client at: {ADMIN_TRUST_CREDENTIALS_URL}"
        ));
    }
    emit_error(&message, as_json, out, err);
}

fn emit_error(message: &str, as_json: bool, out: &mut impl Write, err: &mut impl Write) {
    if as_json {
        let payload = json!({ "error": message });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            let _ = writeln!(out, "{text}");
            return;
        }
    }
    let _ = writeln!(err, "Error: {message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn refuses_secret_cli_flags_in_all_forms() {
        for argv in [
            s(&["check", "--token", "secret"]),
            s(&["check", "--token=secret"]),
            s(&["diff", "--all", "--api-key", "secret"]),
            s(&["apply", "--all", "--api-key=secret"]),
            s(&["check", "--client-secret=secret"]),
            s(&["check", "--secret", "secret"]),
        ] {
            let err = parse_args(&argv).unwrap_err();
            assert_eq!(err.code, 2);
            assert!(err.message.contains("TAILSCALE_OAUTH_CLIENT_ID"));
            assert!(err.message.contains("--token-stdin"));
        }
    }

    #[test]
    fn parses_check_diff_apply_flags() {
        let check = parse_args(&s(&["check", "--tailnet", "example.com", "--json"])).unwrap();
        assert_eq!(
            check,
            ParsedCommand::Execute(PolicyCommand {
                action: PolicyAction::Check,
                spec: PolicySpec::default(),
                tailnet: "example.com".to_string(),
                token_stdin: false,
                json: true,
                preview_user: None,
            })
        );

        let diff = parse_args(&s(&[
            "diff",
            "--src",
            "alice@example.com",
            "--dst",
            "tag:workstation",
            "--mode",
            "view",
            "--mode",
            "control",
            "--feature",
            "clipboard,audio",
            "--delegated",
            "--preview-user",
            "alice@example.com",
            "--token-stdin",
        ]))
        .unwrap();
        assert_eq!(
            diff,
            ParsedCommand::Execute(PolicyCommand {
                action: PolicyAction::Diff,
                spec: PolicySpec {
                    all: false,
                    src: vec!["alice@example.com".to_string()],
                    dst: vec!["tag:workstation".to_string()],
                    modes: vec!["view".to_string(), "control".to_string()],
                    features: vec!["clipboard".to_string(), "audio".to_string()],
                    delegated: true,
                },
                tailnet: "-".to_string(),
                token_stdin: true,
                json: false,
                preview_user: Some("alice@example.com".to_string()),
            })
        );

        let apply = parse_args(&s(&["apply", "--all", "--yes", "--json"])).unwrap();
        assert_eq!(
            apply,
            ParsedCommand::Execute(PolicyCommand {
                action: PolicyAction::Apply { yes: true },
                spec: PolicySpec {
                    all: true,
                    ..Default::default()
                },
                tailnet: "-".to_string(),
                token_stdin: false,
                json: true,
                preview_user: None,
            })
        );
    }

    #[test]
    fn help_output_documents_scopes_and_env_vars() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_streams(&s(&["--help"]), &mut out, &mut err);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("policy_file"));
        assert!(text.contains("devices:core:read"));
        assert!(text.contains("devices:posture_attributes"));
        assert!(text.contains("TAILSCALE_OAUTH_CLIENT_ID"));
        assert!(text.contains("TAILSCALE_OAUTH_CLIENT_SECRET"));
        assert!(text.contains("TAILSCALE_API_KEY"));
        assert!(text.contains("--token-stdin"));
    }

    #[test]
    fn rejects_invalid_flag_combinations() {
        assert_eq!(parse_args(&s(&["check", "--all"])).unwrap_err().code, 2);
        assert_eq!(
            parse_args(&s(&["diff", "--all", "--yes"]))
                .unwrap_err()
                .code,
            2
        );
        assert_eq!(
            parse_args(&s(&[
                "apply",
                "--all",
                "--preview-user",
                "alice@example.com"
            ]))
            .unwrap_err()
            .code,
            2
        );
        assert_eq!(parse_args(&s(&["diff"])).unwrap_err().code, 2);
    }
}
