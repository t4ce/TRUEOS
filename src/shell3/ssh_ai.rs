//! Plain-text command channel for the AI SSH leg.
//!
//! The AI leg intentionally has no Shell3 prompt, no tab mode, and no terminal
//! rendering. An SSH `exec` request is parsed with `arf`, dispatched to the
//! existing read-only Shell3 services, and answered with plain text.

use alloc::{format, string::String, vec::Vec};
use arf::{Arg, Parser, SubCommand};

const MAX_ARGS: usize = 8;

const USAGE: &str = "usage:\n  log tail [n]\n  log grep <pattern> [n]\n  log profile [list | <name>]\n  log set <area> <level>\n  help\n";

pub(super) struct Reply {
    pub bytes: Vec<u8>,
    pub status: u32,
}

pub(super) fn run(command: &str) -> Reply {
    let mut tokens = [""; MAX_ARGS];
    let count = tokenize(command, &mut tokens);
    if count == 0 {
        return text(USAGE, 1);
    }

    let mut argv = [""; MAX_ARGS + 1];
    argv[0] = "trueos-ai";
    for index in 0..count {
        argv[index + 1] = tokens[index];
    }

    let first = tokens[0];
    if first == "help" || first == "--help" || first == "-h" {
        return text(USAGE, 0);
    }

    let parser = Parser::<0, 1, 4>::new("trueos-ai", "1")
        .subcmd(
            SubCommand::<4>::new("log")
                .about("Read the live kernel log")
                .arg(Arg::positional("action"))
                .arg(Arg::positional("pattern"))
                .arg(Arg::positional("count")),
        );

    match parser.parse_sub::<4, _>(&argv[..count + 1]) {
        Ok(result) => {
            if result.help_requested() {
                return text(USAGE, 0);
            }
            match result.subcommand() {
                Some(("log", matches)) => render_log(matches),
                Some(_) => text(USAGE, 1),
                None => text(USAGE, 1),
            }
        }
        Err(error) => text(&format!("{error}\n"), 1),
    }
}

fn render_log(matches: &arf::Matches<'_, 4, 4>) -> Reply {
    let Some(action) = matches.positional(0) else {
        return text("log: expected tail, grep, profile, or set\n", 1);
    };
    if !matches!(action, "tail" | "grep" | "profile" | "set") {
        return text("log: expected tail, grep, profile, or set\n", 1);
    }

    let mut args = String::from(action);
    if let Some(value) = matches.positional(1) {
        args.push(' ');
        args.push_str(value);
    }
    if let Some(value) = matches.positional(2) {
        args.push(' ');
        args.push_str(value);
    }

    if action == "profile" {
        return render_profile(matches);
    }
    if action == "set" {
        return render_set(matches);
    }

    let lines = super::system_log::dump(&args);
    let mut bytes = Vec::new();
    for line in lines {
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
    }
    if bytes.is_empty() {
        bytes.extend_from_slice(b"(no log output)\n");
    }
    Reply { bytes, status: 0 }
}

fn render_profile(matches: &arf::Matches<'_, 4, 4>) -> Reply {
    match matches.positional(1) {
        None => text(
            &format!("{}\n", super::system_log::profile_snapshot()),
            0,
        ),
        Some("list") => {
            let mut bytes = Vec::new();
            for name in super::system_log::profile_list() {
                bytes.extend_from_slice(name.as_bytes());
                bytes.push(b'\n');
            }
            Reply { bytes, status: 0 }
        }
        Some(name) => match super::system_log::apply_profile(name) {
            Ok(line) => text(&format!("{line}\n"), 0),
            Err(error) => text(&format!("{error}\n"), 1),
        },
    }
}

fn render_set(matches: &arf::Matches<'_, 4, 4>) -> Reply {
    match (matches.positional(1), matches.positional(2)) {
        (Some(area), Some(level)) => match super::system_log::set_area_level(area, level) {
            Ok(line) => text(&format!("{line}\n"), 0),
            Err(error) => text(&format!("{error}\n"), 1),
        },
        _ => text("usage: log set <area> <level>\n", 1),
    }
}

fn text(value: &str, status: u32) -> Reply {
    Reply {
        bytes: value.as_bytes().to_vec(),
        status,
    }
}

fn tokenize<'a>(command: &'a str, out: &mut [&'a str]) -> usize {
    let mut count = 0;
    let mut start = None;
    let mut quote = None;
    for (index, ch) in command.char_indices() {
        if let Some(quote_char) = quote {
            if ch == quote_char {
                if let Some(begin) = start.take() {
                    if count == out.len() {
                        return count;
                    }
                    out[count] = &command[begin..index];
                    count += 1;
                }
                quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            if start.is_none() {
                start = Some(index + ch.len_utf8());
            }
        } else if ch.is_ascii_whitespace() {
            if let Some(begin) = start.take() {
                if count == out.len() {
                    return count;
                }
                out[count] = &command[begin..index];
                count += 1;
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(begin) = start {
        if count == out.len() {
            return count;
        }
        if quote.is_none() {
            out[count] = &command[begin..];
            count += 1;
        } else {
            out[count] = &command[begin..];
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_is_plain_text() {
        let reply = run("help");
        assert_eq!(reply.status, 0);
        assert!(core::str::from_utf8(&reply.bytes).unwrap().contains("log grep"));
    }

    #[test]
    fn tokenizer_keeps_separate_arguments() {
        let mut tokens = [""; MAX_ARGS];
        let count = tokenize("log grep trauma 80", &mut tokens);
        assert_eq!(&tokens[..count], ["log", "grep", "trauma", "80"]);
    }

    #[test]
    fn tokenizer_keeps_quoted_profile_names() {
        let mut tokens = [""; MAX_ARGS];
        let count = tokenize("log profile \"Blueprint / HV\"", &mut tokens);
        assert_eq!(&tokens[..count], ["log", "profile", "Blueprint / HV"]);
    }

    #[test]
    fn parser_routes_the_log_subcommand() {
        let reply = run("log tail 5");
        assert_eq!(reply.status, 0);
        assert!(!reply.bytes.is_empty());
    }
}
