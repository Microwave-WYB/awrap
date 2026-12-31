//! `awrap submit` and `awrap status`: clients of the enclosing run.

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::cli::SubmitArgs;
use crate::mcp_server::absolutize;
use crate::protocol::{Request, Response, Submission, send_request};

fn endpoint() -> Result<(PathBuf, String), String> {
    let socket = std::env::var_os("AWRAP_SOCKET")
        .filter(|v| !v.is_empty())
        .ok_or("AWRAP_SOCKET is not set; run this from inside `awrap run`")?;
    let token = std::env::var("AWRAP_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or("AWRAP_TOKEN is not set; run this from inside `awrap run`")?;
    Ok((PathBuf::from(socket), token))
}

fn call(request: Request) -> Result<Response, String> {
    let (socket, token) = endpoint()?;
    send_request(&socket, &token, request).map_err(|e| e.to_string())
}

pub fn submit(args: SubmitArgs) -> ExitCode {
    let mut submission = Submission {
        summary: args.summary,
        ..Submission::default()
    };
    if let Some(content) = args.content {
        submission.content = Some(content);
    } else if let Some(file) = args.file {
        let cwd = match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(err) => {
                eprintln!("awrap submit: cannot read the current directory: {err}");
                return ExitCode::from(2);
            }
        };
        submission.path = Some(absolutize(&cwd, &file));
    } else if args.stdin {
        let mut content = String::new();
        if let Err(err) = std::io::stdin().read_to_string(&mut content) {
            eprintln!("awrap submit: cannot read stdin: {err}");
            return ExitCode::from(2);
        }
        submission.content = Some(content);
    }
    match call(Request::Submit(submission)) {
        Ok(response @ Response::Accepted { .. }) => {
            println!("{}", response.render());
            ExitCode::SUCCESS
        }
        Ok(response) => {
            eprintln!("{}", response.render());
            ExitCode::from(1)
        }
        Err(message) => {
            eprintln!("awrap submit: {message}");
            ExitCode::from(2)
        }
    }
}

pub fn status() -> ExitCode {
    match call(Request::Status) {
        Ok(response @ Response::Status(_)) => {
            println!("{}", response.render());
            ExitCode::SUCCESS
        }
        Ok(response) => {
            eprintln!("{}", response.render());
            ExitCode::from(1)
        }
        Err(message) => {
            eprintln!("awrap status: {message}");
            ExitCode::from(2)
        }
    }
}
