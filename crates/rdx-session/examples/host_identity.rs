use rdx_session::{
    DesktopTarget, Error, HostIdentity, HostInstance, PublicAddress, PublicTarget, Session,
};
use serde_json::json;
use std::{env, net::SocketAddr, process::ExitCode};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let arguments: Vec<String> = env::args().skip(1).collect();
    if !matches!(arguments.as_slice(), [mode, _, _] if mode == "observe")
        && !matches!(arguments.as_slice(), [mode, _, _, _] if mode == "reject")
    {
        return Err(
            "usage: host_identity observe ADDRESS NODE | reject ADDRESS NODE INSTANCE".into(),
        );
    }
    let address: SocketAddr = arguments[1].parse()?;
    let node = &arguments[2];
    if node.is_empty() {
        return Err("expected node must not be empty".into());
    }
    let mut report = json!({
        "schema_version": 1,
        "version": env!("CARGO_PKG_VERSION"),
        "platform": {"os": env::consts::OS, "arch": env::consts::ARCH},
    });
    if arguments[0] == "observe" {
        let target = PublicTarget::selected(vec![PublicAddress::try_from(address)?], node.clone())?;
        let observation = Session::query_status(&target).await?;
        report["result"] = json!("observed");
        report["host"] = json!({
            "node": observation.host.node,
            "instance": observation.host.instance.as_str(),
        });
        report["status"] = serde_json::to_value(observation.status)?;
    } else {
        let instance: HostInstance = arguments[3].parse()?;
        let target = DesktopTarget::Observed {
            address,
            host: HostIdentity {
                node: node.clone(),
                instance,
            },
        };
        match Session::connect_desktop(target).await {
            Err(Error::TargetMismatch) => {
                report["result"] = json!("identity_rejected");
            }
            Err(error) => {
                return Err(format!("expected identity rejection, received {error}").into());
            }
            Ok(mut session) => {
                session.close().await?;
                return Err("unexpected desktop admission; accepted session closed".into());
            }
        }
    }
    Ok(report)
}
