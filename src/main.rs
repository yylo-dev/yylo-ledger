use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match yylo_ledger::cli::run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            if let Some(msg) = err.strip_prefix("usage: ") {
                eprintln!("error: {msg}");
                ExitCode::from(2)
            } else {
                eprintln!("error: {err}");
                ExitCode::from(1)
            }
        }
    }
}
