#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() {
    eprintln!("host_unavailable");
    std::process::exit(1);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run() -> waing_bots_host::Result<()> {
    use waing_bots_host::ipc;
    use waing_bots_wire::Fault;
    use std::path::Path;

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--identity" => {
            println!("waing-bots-host {}", waing_host::VERSION);
            Ok(())
        }
        [flag, mode, root, tail @ ..] if flag == "--standard-client" => {
            use ipc::Exchange;
            let invalid = || Fault::new("invalid_request");
            let binding = match (mode.to_str(), tail) {
                (Some("exchange"), []) => Exchange::Instance(None),
                (Some("exchange"), [id]) => {
                    Exchange::Instance(Some(id.to_str().ok_or_else(invalid)?))
                }
                (Some("exchange-roster"), [id]) => {
                    Exchange::Roster(id.to_str().ok_or_else(invalid)?)
                }
                (Some("exchange-provider"), [id]) => {
                    Exchange::Provider(id.to_str().ok_or_else(invalid)?)
                }
                _ => return Err(invalid()),
            };
            ipc::exchange_standard(Path::new(root), binding)
        }
        [mode, root] if mode == "serve-managed" => ipc::service::serve(Path::new(root)),
        #[cfg(feature="google")]
        [mode, root] if mode=="google-owner"=>{
            println!("{}",ipc::service::google_owner(Path::new(root))?);
            Ok(())
        }
        [mode, root] if mode == "service-status" => {
            println!("{}", ipc::service::inspect(Path::new(root), None)?);
            Ok(())
        }
        [mode, root, instance] if mode == "service-stop" => {
            let id = instance.to_str().ok_or_else(|| Fault::new("invalid_request"))?;
            println!("{}", ipc::service::inspect(Path::new(root), Some(id))?);
            Ok(())
        }
        [mode, root] if mode == "serve-personal" => ipc::serve_personal(Path::new(root)),
        [mode, root] if mode == "serve-app" => ipc::serve_app(Path::new(root)),
        [mode, root] if mode == "serve" => ipc::serve(Path::new(root)),
        [mode, root] if mode == "exchange" => ipc::exchange(Path::new(root)),
        [mode, root, approve] if mode=="composio-account" && approve=="--approve" =>
            ipc::composio::local::serve(Path::new(root)),
        [mode, root, approve] if mode=="webhook-admin" && approve=="--approve" =>
            ipc::webhooks::local::serve(Path::new(root),true),
        [mode, root] if mode=="webhook-receive" =>
            ipc::webhooks::local::serve(Path::new(root),false),
        [mode, root, approve] if mode=="slack-action" && approve=="--approve" =>
            waing_bots_host::provider_host::slack_actions::serve(Path::new(root)),
        [mode, root] if mode == "provider" => waing_bots_host::provider_host::serve(Path::new(root)),
        [mode, root] if mode == "telegram" => waing_bots_host::telegram_host::serve(Path::new(root)),
        [mode, root] if mode == "telegram-status" => {
            waing_bots_host::telegram_host::status(Path::new(root))
        }
        [mode, root, roster] if mode == "exchange-roster" || mode == "exchange-provider" => {
            let id = roster
                .to_str()
                .ok_or_else(|| Fault::new("invalid_request"))?;
            if mode == "exchange-provider" {
                ipc::exchange_provider(Path::new(root), id)
            } else {
                ipc::exchange_roster(Path::new(root), id)
            }
        }
        [mode, root, instance] if mode == "exchange" => {
            let expected = instance
                .to_str()
                .ok_or_else(|| Fault::new("invalid_request"))?;
            ipc::exchange_bound(Path::new(root), Some(expected))
        }
        _ => Err(Fault::new("invalid_request")),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() {
    if let Err(error) = run() {
        eprintln!("{}", error.code);
        // Stable child exit codes keep private stderr out of the client.
        std::process::exit(match error.code {
            "host_running" => 1,
            "access_denied" => 2,
            "migration_failed" => 3,
            "storage_error" => 4,
            _ => 5,
        });
    }
}
