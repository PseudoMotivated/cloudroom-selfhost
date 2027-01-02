mod self_update;
mod state_cli;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("state") => {
            if let Err(err) = state_cli::run_state_cli(&args[1..]) {
                eprintln!("cloudroom-self-update-apply state error: {err}");
                std::process::exit(1);
            }
        }
        Some("self-update-apply") => {
            if let Err(err) = self_update::run_self_update_apply(&args[1..]) {
                eprintln!("ERROR: {err}");
                let code = err
                    .strip_prefix("self-update failed (exit ")
                    .and_then(|message| message.split_once(')'))
                    .and_then(|(code, _)| code.parse::<i32>().ok())
                    .unwrap_or(1);
                std::process::exit(code);
            }
        }
        Some("check-release") => {
            if let Err(err) = self_update::run_check_release(&args[1..]) {
                eprintln!("ERROR: {err}");
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!(
                "usage: cloudroom-self-update-apply <state|self-update-apply|check-release> [options]"
            );
            std::process::exit(2);
        }
    }
}
