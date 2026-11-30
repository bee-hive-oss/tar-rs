//! Faithful Rust port of GNU tar 1.35.
//!
//! This stub handles `--help` and `--version` only. Later commits fill in
//! option parsing and the rest of the tool.

fn program_name() -> String {
    std::env::args()
        .next()
        .unwrap_or_else(|| "tar".to_string())
}

fn version_text() -> &'static str {
    include_str!("version.txt")
}

fn help_text() -> &'static str {
    include_str!("help.txt")
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let prog = program_name();
    if args.iter().any(|a| a == "--help") {
        print!("{}", help_text());
        return;
    }
    if args.iter().any(|a| a == "--version") {
        print!("{}", version_text());
        return;
    }
    // Not yet a full implementation. Exit 2 so the official suite records a
    // failure rather than a false pass.
    let name = std::path::Path::new(&prog)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tar");
    if args.len() > 1 {
        eprintln!("{name}: Try '{name} --help' for more information.");
        std::process::exit(2);
    }
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_matches_tar_1_35() {
        let text = version_text();
        assert!(text.contains("tar (GNU tar) 1.35"));
        assert!(text.contains("John Gilmore"));
    }

    #[test]
    fn help_lists_expected_flags_and_bug_address() {
        let body = help_text();
        assert!(body.contains("--create"));
        assert!(body.contains("bug-tar@gnu.org"));
    }
}
