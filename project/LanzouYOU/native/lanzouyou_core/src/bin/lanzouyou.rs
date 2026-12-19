use std::{
    env,
    io::{self, BufRead, Write},
};

type Dispatcher = fn(&str) -> String;

fn main() {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("dispatch") => dispatch_once(args, lanzouyou_core::dispatch_json),
        Some("parser-dispatch") => dispatch_once(args, lanzouyou_core::parser_dispatch_json),
        Some("management-dispatch") => {
            dispatch_once(args, lanzouyou_core::management_dispatch_json)
        }
        Some("serve") | None => serve(lanzouyou_core::dispatch_json),
        Some("serve-parser") => serve(lanzouyou_core::parser_dispatch_json),
        Some("serve-management") => serve(lanzouyou_core::management_dispatch_json),
        Some("--help") | Some("-h") | Some("help") => print_help(),
        Some(other) => fail(&format!("unknown command: {other}")),
    }
}

fn dispatch_once(args: impl Iterator<Item = String>, dispatcher: Dispatcher) {
    let request = args.collect::<Vec<_>>().join(" ");
    if request.trim().is_empty() {
        fail("dispatch requires one JSON command");
    }
    println!("{}", dispatcher(&request));
}

fn serve(dispatcher: Dispatcher) {
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(error) => fail(&format!("stdin read failed: {error}")),
        };
        if line.trim().is_empty() {
            continue;
        }
        let response = dispatcher(&line);
        if writeln!(stdout, "{response}")
            .and_then(|_| stdout.flush())
            .is_err()
        {
            std::process::exit(2);
        }
    }
}

fn print_help() {
    println!(
        "lanzouyou [serve|serve-parser|serve-management|dispatch <json>|parser-dispatch <json>|management-dispatch <json>]\n\nparser-* exposes only the standalone user/parser core; management-* exposes only the authenticated cloud-management core. Legacy serve/dispatch keeps the combined compatibility ABI."
    );
}

fn fail(message: &str) -> ! {
    eprintln!("lanzouyou: {message}");
    std::process::exit(2);
}
