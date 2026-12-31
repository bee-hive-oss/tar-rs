//! Faithful Rust port of GNU tar 1.35.
//!
//! --help and --version match GNU tar 1.35. Archive listing and extraction
//! read records with checked lengths, so a short read is clipped to the bytes
//! actually received and never indexes past the record buffer.

use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};

const BLOCK: usize = 512;
const DEFAULT_BLOCKING_FACTOR: usize = 20;

fn program_name() -> String {
    std::env::args_os().next().map_or_else(
        || "tar".to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn version_text() -> &'static str {
    include_str!("version.txt")
}

fn help_text() -> &'static str {
    include_str!("help.txt")
}

/// True when `option` is given before a `--`. After it every argument is a file name.
fn has_option(args: &[String], option: &str) -> bool {
    args.iter().take_while(|a| *a != "--").any(|a| a == option)
}

/// Print a text and return the exit status. `print!` would panic on a full
/// device or a closed pipe.
fn print_text(mut out: impl Write, text: &str) -> i32 {
    if let Err(err) = out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        let reason = err.to_string();
        let reason = reason.split(" (os error").next().unwrap_or_default();
        eprintln!("tar: stdout: write error: {reason}");
        return 2;
    }
    0
}

fn main() {
    let Ok(args) = std::iter::once(program_name().into())
        .chain(std::env::args_os().skip(1))
        .map(std::ffi::OsString::into_string)
        .collect::<Result<Vec<String>, _>>()
    else {
        eprintln!("tar: arguments that are not UTF-8 are not supported yet");
        std::process::exit(2);
    };
    let prog = program_name();
    if has_option(&args, "--help") {
        std::process::exit(print_text(io::stdout(), help_text()));
    }
    if has_option(&args, "--version") {
        std::process::exit(print_text(io::stdout(), version_text()));
    }
    let name = std::path::Path::new(&prog)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tar");
    if let Some(code) = run_archive_if_requested(&args, name) {
        if let Some(damage) = DAMAGE.take() {
            eprintln!("{name}: {damage}");
            FILE_FAILED.set(true);
        }
        if FILE_FAILED.take() {
            eprintln!("{name}: Exiting with failure status due to previous errors");
            std::process::exit(2);
        }
        std::process::exit(code);
    }
    // Not yet a full implementation. Exit 2 so the official suite records a
    // failure rather than a false pass.
    if args.len() > 1 {
        eprintln!("{name}: Try '{name} --help' for more information.");
        std::process::exit(2);
    }
    std::process::exit(2);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    List,
    Extract,
    /// Extract and print each name first (`-xv`).
    ExtractVerbose,
}

#[derive(Debug)]
struct ArchiveRequest {
    mode: Mode,
    archive: String,
    blocking_factor: usize,
}

fn run_archive_if_requested(args: &[String], name: &str) -> Option<i32> {
    if let Some(req) = parse_create_or_delete(args) {
        return Some(run_create_or_delete(&req, name, wants_verbose(args)));
    }
    let mut req = parse_archive_args(args)?;
    if req.mode == Mode::Extract && wants_verbose(args) {
        req.mode = Mode::ExtractVerbose;
    }
    Some(run_archive(&req, name, Path::new(".")))
}

/// True for `--verbose` or a `v` among short options. After an `f` comes the archive name.
fn wants_verbose(args: &[String]) -> bool {
    args.iter().skip(1).any(|arg| {
        arg == "--verbose"
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg.chars().take_while(|c| *c != 'f').any(|c| c == 'v'))
    })
}

/// True when the environment asks for UTF-8 output, checked in the POSIX order.
fn locale_is_utf8() -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .is_some_and(|value| {
            let value = value.to_string_lossy().to_ascii_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        })
}

/// A member name on one line, with the escapes of GNU tar.
fn quote_name(name: &str, utf8: bool) -> String {
    let mut out = String::new();
    for c in name.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            _ if !c.is_control() && (utf8 || c.is_ascii()) => out.push(c),
            _ => {
                for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                    out.push_str(&format!("\\{byte:03o}"));
                }
            }
        }
    }
    out
}

fn print_name(mut out: impl Write, name: &str) -> Result<(), String> {
    writeln!(out, "{}", quote_name(name, locale_is_utf8()))
        .map_err(|e| format!("stdout: write error: {}", io_message(&e)))
}

/// shortcut: names are kept as text, so other bytes were replaced on the way
/// here. Leave such a member out instead of using a different name.
fn without_replaced_names(mut members: Vec<Member>) -> Vec<Member> {
    members.retain(|member| {
        let replaced = member.name.contains(char::REPLACEMENT_CHARACTER);
        if replaced {
            report_failed_file(&format!(
                "{}: names that are not UTF-8 are not supported yet",
                member.name
            ));
        }
        !replaced
    });
    members
}

/// Names are only quoted for the list. Extraction needs them unchanged.
fn quoted_for_list(mode: Mode, mut members: Vec<Member>) -> Vec<Member> {
    if mode == Mode::List {
        let utf8 = locale_is_utf8();
        for member in &mut members {
            member.name = quote_name(&member.name, utf8);
        }
    }
    members
}

/// `None` for a second, different operation, which GNU tar refuses.
fn set_mode(slot: &mut Option<Mode>, mode: Mode) -> Option<()> {
    slot.replace(mode)
        .is_none_or(|old| old == mode)
        .then_some(())
}

/// `None` for a second archive. GNU tar takes more than one only with `-M`.
fn set_archive(slot: &mut Option<String>, path: &str) -> Option<()> {
    slot.replace(path.to_string()).is_none().then_some(())
}

fn parse_archive_args(args: &[String]) -> Option<ArchiveRequest> {
    let mut mode: Option<Mode> = None;
    let mut archive: Option<String> = None;
    let mut blocking_factor = DEFAULT_BLOCKING_FACTOR;
    let mut i = 1;
    let mut saw_archive_op = false;
    let mut verbose = false;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--list" || arg == "-t" {
            set_mode(&mut mode, Mode::List)?;
            saw_archive_op = true;
            i += 1;
            continue;
        }
        if arg == "--extract" || arg == "--get" || arg == "-x" {
            set_mode(&mut mode, Mode::Extract)?;
            saw_archive_op = true;
            i += 1;
            continue;
        }
        if arg == "--file" || arg == "-f" {
            i += 1;
            set_archive(&mut archive, args.get(i)?)?;
            i += 1;
            continue;
        }
        if let Some(path) = arg.strip_prefix("--file=") {
            set_archive(&mut archive, path)?;
            i += 1;
            continue;
        }
        if let Some(path) = arg.strip_prefix("-f")
            && !path.is_empty()
        {
            set_archive(&mut archive, path)?;
            i += 1;
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--blocking-factor=") {
            // A record is allocated in one piece: at most 2 GiB.
            blocking_factor = rest.parse().ok().filter(|n| (1..=1 << 22).contains(n))?;
            i += 1;
            continue;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
            let cluster = &arg[1..];
            let mut chars = cluster.chars().peekable();
            let mut consumed_cluster = true;
            let mut local_mode = mode;
            let mut local_archive = archive.clone();
            let mut saw_f = false;
            while let Some(c) = chars.next() {
                match c {
                    't' => {
                        set_mode(&mut local_mode, Mode::List)?;
                        saw_archive_op = true;
                    }
                    'x' => {
                        set_mode(&mut local_mode, Mode::Extract)?;
                        saw_archive_op = true;
                    }
                    'v' => verbose = true,
                    'f' => {
                        saw_f = true;
                        let rest: String = chars.collect();
                        if rest.is_empty() {
                            i += 1;
                            set_archive(&mut local_archive, args.get(i)?)?;
                        } else {
                            set_archive(&mut local_archive, &rest)?;
                        }
                        break;
                    }
                    _ => {
                        consumed_cluster = false;
                        break;
                    }
                }
            }
            if consumed_cluster && (saw_archive_op || saw_f || local_mode.is_some()) {
                mode = local_mode;
                archive = local_archive;
                i += 1;
                continue;
            }
        }
        // Naming single members is not supported yet.
        return None;
    }
    let mode = mode?;
    if mode == Mode::List && verbose {
        // The long listing does not exist yet.
        return None;
    }
    let archive = archive?;
    Some(ArchiveRequest {
        mode,
        archive,
        blocking_factor,
    })
}

fn run_archive(req: &ArchiveRequest, name: &str, dest: &Path) -> i32 {
    let mut file = match File::open(&req.archive) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{name}: {}: Cannot open: {}", req.archive, io_message(&e));
            eprintln!("{name}: Error is not recoverable: exiting now");
            return 2;
        }
    };
    let keep_data = req.mode != Mode::List;
    let members =
        read_members(&mut file, req.blocking_factor, keep_data).map(without_replaced_names);
    match members.map(|m| quoted_for_list(req.mode, m)) {
        Ok(members) => {
            for member in &members {
                match req.mode {
                    Mode::List => {
                        if let Err(e) = writeln!(io::stdout(), "{}", member.name) {
                            eprintln!("{name}: stdout: write error: {}", io_message(&e));
                            return 2;
                        }
                    }
                    Mode::Extract | Mode::ExtractVerbose => {
                        if req.mode == Mode::ExtractVerbose
                            && let Err(msg) = print_name(io::stdout(), &member.name)
                        {
                            eprintln!("{name}: {msg}");
                            return 2;
                        }
                        if let Err(msg) = extract_archive_member(dest, member) {
                            eprintln!("{name}: {msg}");
                            return 2;
                        }
                    }
                }
            }
            0
        }
        Err(msg) => {
            eprintln!("{name}: {msg}");
            eprintln!("{name}: Error is not recoverable: exiting now");
            2
        }
    }
}

fn io_message(err: &io::Error) -> String {
    let raw = err.to_string();
    if let Some(idx) = raw.find(" (os error ") {
        raw[..idx].to_string()
    } else {
        raw
    }
}

#[derive(Debug)]
struct Member {
    /// Set for a hard link: the member it is another name for.
    link_target: Option<String>,
    name: String,
    /// `data` holds only the areas between the holes.
    sparse: bool,
    data: Vec<u8>,
    directory: bool,
}

thread_local! {
    /// What is wrong with an archive that `read_members` could read in part.
    static DAMAGE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Read an archive in records of blocking_factor * 512 bytes.
///
/// Without `keep_data` the members come without their content, which a list
/// does not need.
///
/// A damaged archive still gives its intact members, and `DAMAGE` is set.
///
/// A read that returns fewer bytes than the record size is clipped to the
/// bytes actually received. Header views are 512-byte slices taken from that
/// clipped prefix, so no index is formed past the bytes read.
fn read_members(
    reader: &mut dyn Read,
    blocking_factor: usize,
    keep_data: bool,
) -> Result<Vec<Member>, String> {
    let factor = blocking_factor.max(1);
    let record_size = BLOCK
        .checked_mul(factor)
        .ok_or_else(|| "blocking factor is too large".to_string())?;
    let mut record = vec![0u8; record_size];
    let mut members = Vec::new();
    let mut state = ReadState::Header;
    let mut saw_end = false;
    let mut pending_name: Option<String> = None;
    let mut pending_link: Option<String> = None;
    let mut read_any = false;

    loop {
        let n = read_record(reader, &mut record)?;
        if n == 0 {
            break;
        }
        read_any = true;
        // Clip to the bytes actually received. n is never larger than the buffer.
        let received = record
            .get(..n)
            .ok_or_else(|| "short read exceeded the record buffer".to_string())?;
        let (blocks, partial) = received.as_chunks::<BLOCK>();
        for block in blocks {
            if matches!(state, ReadState::Header)
                && block.iter().any(|b| *b != 0)
                && !checksum_ok(block)
            {
                // The next header is found by its checksum, as in GNU tar.
                let message = if members.is_empty() {
                    "This does not look like a tar archive"
                } else {
                    "Skipping to next header"
                };
                DAMAGE.set(Some(message.to_string()));
                pending_name = None;
                pending_link = None;
                continue;
            }
            step_block(
                block,
                keep_data,
                &mut state,
                &mut members,
                &mut saw_end,
                &mut pending_name,
                &mut pending_link,
            )?;
            // Whatever follows the end marker is not part of the archive.
            if saw_end {
                return Ok(members);
            }
        }
        if !partial.is_empty() {
            return cut_off(members);
        }
        if n < record_size {
            continue;
        }
    }

    if !read_any {
        return Err("This does not look like a tar archive".to_string());
    }
    match state {
        ReadState::Header if pending_name.is_none() => Ok(members),
        _ => cut_off(members),
    }
}

/// The result for an archive that ends too early.
fn cut_off(members: Vec<Member>) -> Result<Vec<Member>, String> {
    let message = "Unexpected EOF in archive".to_string();
    if members.is_empty() {
        // Damage found before says more about the file than its end does.
        return Err(DAMAGE.take().unwrap_or(message));
    }
    DAMAGE.set(Some(message));
    Ok(members)
}

fn read_record(reader: &mut dyn Read, record: &mut [u8]) -> Result<usize, String> {
    let mut filled = 0usize;
    while filled < record.len() {
        let slot = record
            .get_mut(filled..)
            .ok_or_else(|| "record cursor exceeded the record buffer".to_string())?;
        match reader.read(slot) {
            Ok(0) => break,
            Ok(n) => {
                filled = filled
                    .checked_add(n)
                    .ok_or_else(|| "short read length overflow".to_string())?;
                if filled > record.len() {
                    return Err("short read exceeded the record buffer".to_string());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("Read error: {}", io_message(&e))),
        }
    }
    Ok(filled)
}

enum ReadState {
    Header,
    Data {
        /// More blocks of the sparse map come before the data.
        map_continues: bool,
        remaining: usize,
        data: Vec<u8>,
        sparse: bool,
        name: String,
        directory: bool,
        size: usize,
    },
    /// The data of a header that describes the next member: `L`, `K`, `x` or `g`.
    LongName {
        remaining: usize,
        data: Vec<u8>,
        size: usize,
        typeflag: u8,
    },
}

fn step_block(
    block: &[u8],
    keep_data: bool,
    state: &mut ReadState,
    members: &mut Vec<Member>,
    saw_end: &mut bool,
    pending_name: &mut Option<String>,
    pending_link: &mut Option<String>,
) -> Result<(), String> {
    if block.len() != BLOCK {
        return Err("archive block is not 512 bytes".to_string());
    }
    match state {
        ReadState::Header => {
            // GNU tar stops at the first zero block, even when it is a lone one.
            if block.iter().all(|b| *b == 0) {
                *saw_end = true;
                return Ok(());
            }
            let mut header = parse_header(block)?;
            let typeflag = block.get(156).copied().unwrap_or(b'0');
            if matches!(typeflag, b'L' | b'K' | b'x' | b'g') {
                if header.size == 0 {
                    return Ok(());
                }
                *state = ReadState::LongName {
                    remaining: padded_size(header.size)?,
                    data: Vec::new(),
                    size: header.size,
                    typeflag,
                };
                return Ok(());
            }
            let name = pending_name.take().unwrap_or(header.name);
            if let Some(target) = pending_link.take() {
                if header.link_target.is_some() {
                    header.link_target = Some(target);
                } else if keep_data && typeflag == b'2' {
                    DAMAGE.set(Some(format!(
                        "{name}: this symbolic link is not supported yet"
                    )));
                }
            }
            // The header holds only the first 100 bytes of a long name. A slash at the
            // end of those may be one in the middle.
            header.directory |= name.ends_with('/');
            // A directory from `--incremental` (`D`) is followed by a list of its files.
            if header.size == 0 || (header.directory && typeflag != b'D') {
                members.push(Member {
                    link_target: header.link_target,
                    name,
                    sparse: typeflag == b'S',
                    data: Vec::new(),
                    directory: header.directory,
                });
                return Ok(());
            }
            *state = ReadState::Data {
                map_continues: typeflag == b'S' && block.get(482).is_some_and(|b| *b != 0),
                remaining: padded_size(header.size)?,
                data: Vec::new(),
                sparse: typeflag == b'S',
                name,
                directory: header.directory,
                size: header.size,
            };
            Ok(())
        }
        ReadState::Data {
            map_continues,
            remaining,
            data,
            sparse,
            name,
            directory,
            size,
        } => {
            if *map_continues {
                *map_continues = block.get(504).is_some_and(|b| *b != 0);
                return Ok(());
            }
            let take = (*remaining).min(BLOCK);
            let piece = block
                .get(..take)
                .ok_or_else(|| "archive block is shorter than expected".to_string())?;
            if keep_data {
                data.extend_from_slice(piece);
            }
            *remaining -= take;
            if *remaining == 0 {
                data.truncate(*size);
                members.push(Member {
                    link_target: None,
                    name: name.clone(),
                    sparse: *sparse,
                    data: std::mem::take(data),
                    directory: *directory,
                });
                *state = ReadState::Header;
            }
            Ok(())
        }
        ReadState::LongName {
            remaining,
            data,
            size,
            typeflag,
        } => {
            let take = (*remaining).min(BLOCK);
            let piece = block
                .get(..take)
                .ok_or_else(|| "archive block is shorter than expected".to_string())?;
            data.extend_from_slice(piece);
            *remaining -= take;
            if *remaining == 0 {
                data.truncate(*size);
                match typeflag {
                    b'L' => *pending_name = Some(field_string(data)),
                    b'K' => *pending_link = Some(field_string(data)),
                    _ => {
                        match pax_records(data) {
                            Ok(records) => {
                                let link = records.iter().rfind(|(key, _)| key == "linkpath");
                                if let Some((_, target)) = link {
                                    *pending_link = Some(target.clone());
                                }
                                if let Some(path) = next_name(records, *typeflag == b'g')? {
                                    *pending_name = Some(path);
                                }
                            }
                            // GNU tar goes on, too: the member itself may be intact.
                            Err(message) => DAMAGE.set(Some(message)),
                        }
                    }
                }
                *state = ReadState::Header;
            }
            Ok(())
        }
    }
}

/// Split a pax header into its `LENGTH KEY=VALUE` records.
fn pax_records(mut data: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut records = Vec::new();
    while !data.is_empty() {
        let record = data
            .iter()
            .position(|b| *b == b' ')
            .and_then(|space| {
                let length = std::str::from_utf8(&data[..space]).ok()?.parse().ok()?;
                let record = data.get(space + 1..length)?.strip_suffix(b"\n")?;
                data = &data[length..];
                Some(record)
            })
            .ok_or_else(|| "Malformed extended header".to_string())?;
        let record = String::from_utf8_lossy(record);
        let (key, value) = record.split_once('=').ok_or("Malformed extended header")?;
        records.push((key.to_string(), value.to_string()));
    }
    Ok(records)
}

fn unsupported_record(key: &str) -> String {
    format!("the pax header record '{key}' is not supported yet")
}

/// The new name that pax records give to the next member. Other records that
/// would change the name or the data are errors, any other one is skipped, as
/// GNU tar does with unknown ones.
fn next_name(records: Vec<(String, String)>, global: bool) -> Result<Option<String>, String> {
    let mut path = None;
    for (key, value) in records {
        match key.as_str() {
            "path" if !global => path = Some(value),
            "linkpath" if !global => {}
            "path" | "linkpath" | "size" | "SCHILY.realsize" => {
                return Err(unsupported_record(&key));
            }
            _ if key.starts_with("GNU.") => return Err(unsupported_record(&key)),
            _ => {}
        }
    }
    Ok(path)
}

/// The name that a pax header gives to the member after it. A sparse file has
/// its real name in a record of its own.
fn pax_member_name(data: &[u8]) -> Result<Option<String>, String> {
    let mut path = None;
    let mut sparse_name = None;
    for (key, value) in pax_records(data)? {
        match key.as_str() {
            "path" => path = Some(value),
            "GNU.sparse.name" => sparse_name = Some(value),
            // The member ends somewhere else than its own header says.
            "size" => return Err(unsupported_record(&key)),
            _ => {}
        }
    }
    Ok(sparse_name.or(path))
}

fn padded_size(size: usize) -> Result<usize, String> {
    let rem = size % BLOCK;
    if rem == 0 {
        Ok(size)
    } else {
        size.checked_add(BLOCK - rem)
            .ok_or_else(|| "archive member size overflow".to_string())
    }
}

struct Header {
    link_target: Option<String>,
    name: String,
    size: usize,
    directory: bool,
}

fn parse_header(block: &[u8]) -> Result<Header, String> {
    if block.len() != BLOCK {
        return Err("archive header is not 512 bytes".to_string());
    }
    let stored = parse_octal(block.get(148..156).unwrap_or(&[]))?;
    let sum: u32 = block
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                b' ' as u32
            } else {
                *b as u32
            }
        })
        .sum();
    if stored != sum as usize {
        return Err("bad header checksum".to_string());
    }
    let full = header_name(block);
    let size = data_size(block)?;
    let typeflag = block.get(156).copied().unwrap_or(b'0');
    let directory = typeflag == b'5';
    Ok(Header {
        link_target: (typeflag == b'1')
            .then(|| field_string(block.get(157..257).unwrap_or(&[]))),
        name: full,
        size,
        directory,
    })
}

fn field_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn parse_octal(bytes: &[u8]) -> Result<usize, String> {
    // GNU tar stores a number too big for the octal field as a big-endian
    // binary one and marks it with the high bit of the first byte.
    if let Some((first, rest)) = bytes.split_first()
        && first & 0x80 != 0
    {
        return rest
            .iter()
            .try_fold(usize::from(first & 0x7f), |n, b| {
                n.checked_mul(256)?.checked_add(usize::from(*b))
            })
            .ok_or_else(|| "number out of range in archive header".to_string());
    }
    let text = bytes
        .iter()
        .copied()
        .filter(|b| *b != 0 && *b != b' ')
        .map(|b| b as char)
        .collect::<String>();
    if text.is_empty() {
        return Ok(0);
    }
    usize::from_str_radix(&text, 8).map_err(|_| "invalid octal field in archive header".to_string())
}

fn proc_child(dir: &File, name: &std::ffi::OsStr) -> PathBuf {
    use std::os::unix::io::AsRawFd;
    let mut path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    path.push(name);
    path
}

fn open_dir_path(path: &Path) -> Result<File, String> {
    File::open(path).map_err(|e| format!("{}: {}", path.display(), io_message(&e)))
}

fn descend_dirs(start: &File, components: &[std::ffi::OsString], create: bool) -> Result<File, String> {
    let mut current = start
        .try_clone()
        .map_err(|e| format!("clone directory: {}", io_message(&e)))?;
    for component in components {
        let child = proc_child(&current, component);
        if create {
            match fs::create_dir(&child) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{}: {}", component.to_string_lossy(), io_message(&e))),
            }
        }
        current = File::open(&child)
            .map_err(|e| format!("{}: {}", component.to_string_lossy(), io_message(&e)))?;
    }
    Ok(current)
}

/// Make `new`, the path for the member `name`, a hard link to the member `target`.
fn extract_hard_link(root: &File, new: &Path, name: &str, target: &str) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if target.contains(char::REPLACEMENT_CHARACTER) {
        return Err(format!(
            "{name}: names that are not UTF-8 are not supported yet"
        ));
    }
    let components = path_components(&safe_relative(target)?);
    let (dirs, last) = components.split_at(components.len().saturating_sub(1));
    let parent = descend_dirs(root, dirs, false)?;
    let old = proc_child(&parent, last.first().ok_or("empty hard link target")?);
    let mut linked = fs::hard_link(&old, new);
    if let (Err(_), Ok(from), Ok(there)) =
        (&linked, fs::symlink_metadata(&old), fs::symlink_metadata(new))
    {
        // Something is in the way. It may already be the same file.
        linked = if (from.dev(), from.ino()) == (there.dev(), there.ino()) {
            Ok(())
        } else {
            fs::remove_file(new).and_then(|()| fs::hard_link(&old, new))
        };
    }
    linked.map_err(|e| format!("{name}: Cannot hard link to '{target}': {}", io_message(&e)))
}

fn path_components(path: &Path) -> Vec<std::ffi::OsString> {
    let mut out = Vec::new();
    for comp in path.components() {
        if let Component::Normal(part) = comp {
            out.push(part.to_os_string());
        }
    }
    out
}

fn extract_archive_member(dest: &Path, member: &Member) -> Result<(), String> {
    let rel = safe_relative(&member.name)?;
    let components = path_components(&rel);
    if components.is_empty() {
        return Err("empty member name".to_string());
    }
    let root = open_dir_path(dest)?;
    if member.sparse {
        return Err(format!("{}: extracting sparse files is not supported yet", member.name));
    }
    let (dirs, last) = components.split_at(components.len() - 1);
    let parent = descend_dirs(&root, dirs, true)?;
    if let Some(old) = &member.link_target {
        return extract_hard_link(&root, &proc_child(&parent, &last[0]), &member.name, old);
    }
    // Writing into a file with several names would change all of them. GNU tar
    // gives this one a new file.
    let existing = fs::symlink_metadata(proc_child(&parent, &last[0]));
    if !member.directory && existing.is_ok_and(|m| m.is_file() && std::os::unix::fs::MetadataExt::nlink(&m) > 1) {
        fs::remove_file(proc_child(&parent, &last[0]))
            .map_err(|e| format!("{}: {}", member.name, io_message(&e)))?;
    }
    let target = proc_child(&parent, &last[0]);
    if member.directory {
        match fs::create_dir(&target) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(format!("{}: {}", member.name, io_message(&e)));
            }
        }
        return Ok(());
    }
    let mut file =
        File::create(&target).map_err(|e| format!("{}: {}", member.name, io_message(&e)))?;
    file.write_all(&member.data)
        .map_err(|e| format!("{}: {}", member.name, io_message(&e)))?;
    Ok(())
}

fn safe_relative(name: &str) -> Result<PathBuf, String> {
    let path = Path::new(name);
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(format!(
                    "{name}: refusing to extract outside the destination"
                ));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err("empty member name".to_string());
    }
    Ok(out)
}

#[derive(Debug)]
struct CreateDeleteRequest {
    delete: bool,
    archive: String,
    sparse: bool,
    files: Vec<String>,
}

fn parse_create_or_delete(args: &[String]) -> Option<CreateDeleteRequest> {
    let mut create = false;
    let mut delete = false;
    let mut sparse = false;
    let mut archive: Option<String> = None;
    let mut files = Vec::new();
    let mut i = 1;
    let mut saw_op = false;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--create" || arg == "-c" {
            create = true;
            saw_op = true;
            i += 1;
            continue;
        }
        if arg == "--delete" {
            delete = true;
            saw_op = true;
            i += 1;
            continue;
        }
        if arg == "--sparse" || arg == "-S" {
            sparse = true;
            i += 1;
            continue;
        }
        if arg == "--hole-detection" {
            i += 1;
            let method = args.get(i)?;
            if method != "raw" && method != "seek" {
                return None;
            }
            i += 1;
            continue;
        }
        if let Some(method) = arg.strip_prefix("--hole-detection=") {
            if method != "raw" && method != "seek" {
                return None;
            }
            i += 1;
            continue;
        }
        if arg == "--verbose" || arg == "-v" {
            i += 1;
            continue;
        }
        if arg == "--file" || arg == "-f" {
            i += 1;
            set_archive(&mut archive, args.get(i)?)?;
            i += 1;
            continue;
        }
        if let Some(path) = arg.strip_prefix("--file=") {
            set_archive(&mut archive, path)?;
            i += 1;
            continue;
        }
        if let Some(path) = arg.strip_prefix("-f")
            && !path.is_empty()
        {
            set_archive(&mut archive, path)?;
            i += 1;
            continue;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
            let cluster = &arg[1..];
            let mut chars = cluster.chars().peekable();
            let mut local_create = create;
            let mut local_archive = archive.clone();
            let mut ok = true;
            let mut saw_f = false;
            while let Some(c) = chars.next() {
                match c {
                    'c' => {
                        local_create = true;
                        saw_op = true;
                    }
                    'v' => {}
                    'S' => {
                        sparse = true;
                    }
                    'f' => {
                        saw_f = true;
                        let rest: String = chars.collect();
                        if rest.is_empty() {
                            i += 1;
                            set_archive(&mut local_archive, args.get(i)?)?;
                        } else {
                            set_archive(&mut local_archive, &rest)?;
                        }
                        break;
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && (local_create || saw_f || delete) {
                create = local_create;
                archive = local_archive;
                i += 1;
                continue;
            }
            return None;
        }
        if arg.starts_with('-') {
            return None;
        }
        files.push(arg.clone());
        i += 1;
    }
    if !saw_op || create == delete {
        return None;
    }
    let archive = archive?;
    Some(CreateDeleteRequest {
        delete,
        archive,
        sparse,
        files,
    })
}

fn run_create_or_delete(req: &CreateDeleteRequest, name: &str, verbose: bool) -> i32 {
    if req.delete {
        run_delete(req, name)
    } else if verbose {
        create_archive(req, name, true)
    } else {
        run_create(req, name)
    }
}

fn octal_bytes(value: u64, width: usize) -> Vec<u8> {
    let mut text = format!("{value:o}");
    if text.len() >= width {
        // Too big for octal: GNU tar writes the number as big-endian binary
        // and marks it with the high bit of the first byte.
        let mut out = vec![0; width];
        out[width - 8..].copy_from_slice(&value.to_be_bytes());
        out[0] |= 0x80;
        return out;
    }
    while text.len() + 1 < width {
        text.insert(0, '0');
    }
    let mut out = text.into_bytes();
    out.push(0);
    while out.len() < width {
        out.push(0);
    }
    out.truncate(width);
    out
}

fn write_octal(block: &mut [u8], start: usize, width: usize, value: u64) {
    let field = octal_bytes(value, width);
    block[start..start + width].copy_from_slice(&field);
}

fn finish_checksum(block: &mut [u8]) {
    for b in &mut block[148..156] {
        *b = b' ';
    }
    let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
    let text = format!("{sum:06o}");
    let digits = if text.len() > 6 {
        text[text.len() - 6..].to_string()
    } else {
        text
    };
    let mut field = digits.into_bytes();
    field.push(0);
    field.push(b' ');
    block[148..156].copy_from_slice(&field);
}

fn put_name(block: &mut [u8], name: &str) {
    let bytes = name.as_bytes();
    let n = bytes.len().min(100);
    block[..n].copy_from_slice(&bytes[..n]);
}

struct FileMeta {
    /// Device and inode, the same for all names of a file.
    id: (u64, u64),
    nlink: u64,
    mode: u64,
    uid: u64,
    gid: u64,
    mtime: i64,
}

fn base_header(name: &str, meta: &FileMeta, size: u64, typeflag: u8, oldgnu: bool) -> [u8; BLOCK] {
    let mut block = [0u8; BLOCK];
    put_name(&mut block, name);
    write_octal(&mut block, 100, 8, meta.mode);
    write_octal(&mut block, 108, 8, meta.uid);
    write_octal(&mut block, 116, 8, meta.gid);
    write_octal(&mut block, 124, 12, size);
    match u64::try_from(meta.mtime) {
        Ok(mtime) => write_octal(&mut block, 136, 12, mtime),
        // GNU tar stores a time before 1970 as a negative big-endian number.
        Err(_) => {
            block[136..140].fill(0xff);
            block[140..148].copy_from_slice(&meta.mtime.to_be_bytes());
        }
    }
    block[156] = typeflag;
    if oldgnu {
        block[257..265].copy_from_slice(b"ustar  \0");
    } else {
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
    }
    finish_checksum(&mut block);
    block
}

fn pad_block(out: &mut Vec<u8>, len: usize) {
    let pad = (BLOCK - (len % BLOCK)) % BLOCK;
    out.extend(std::iter::repeat_n(0u8, pad));
}

/// Store a name that does not fit the header of the next member: `L` for its own
/// name, `K` for the target of a link.
fn append_long_name(out: &mut Vec<u8>, name: &str, meta: &FileMeta, typeflag: u8) {
    let mut payload = name.as_bytes().to_vec();
    payload.push(0);
    let header = base_header("././@LongLink", meta, payload.len() as u64, typeflag, true);
    out.extend_from_slice(&header);
    let len = payload.len();
    out.extend_from_slice(&payload);
    pad_block(out, len);
}

/// Split off what must not be part of a member name, as in GNU tar: a leading
/// "/" and everything up to the last "..". Such a name could lead out of the
/// directory it is extracted to.
fn split_unsafe_prefix(path: &str) -> (&str, &str) {
    let mut end = 0;
    let mut seen = 0;
    for part in path.split_inclusive('/') {
        seen += part.len();
        if part.trim_end_matches('/') == ".." {
            end = seen;
        }
    }
    let rest = &path[end..];
    end += rest.len() - rest.trim_start_matches('/').len();
    path.split_at(end)
}

/// Say once per prefix what `stored_name` leaves out.
fn report_removed_prefixes(files: &[String], program: &str) {
    let mut seen = vec![""];
    for file in files {
        let (prefix, _) = split_unsafe_prefix(file);
        if !seen.contains(&prefix) {
            eprintln!("{program}: Removing leading `{prefix}' from member names");
            seen.push(prefix);
        }
    }
}

fn stored_name(path: &str) -> String {
    match split_unsafe_prefix(path).1 {
        "" => ".".to_string(),
        name => name.to_string(),
    }
}

/// Data areas of a sparse file, in whole blocks: a reader starts each area at a
/// new block, so only the last one may end inside a block.
fn sparse_segments(data: &[u8]) -> Vec<(usize, usize)> {
    let mut segments: Vec<(usize, usize)> = Vec::new();
    for (i, block) in data.chunks(BLOCK).enumerate() {
        if block.iter().all(|b| *b == 0) {
            continue;
        }
        let start = i * BLOCK;
        match segments.last_mut() {
            Some((offset, len)) if *offset + *len == start => *len += block.len(),
            _ => segments.push((start, block.len())),
        }
    }
    // A hole at the end needs an empty last area, or the file comes out short.
    if segments.last().is_none_or(|(offset, len)| offset + len < data.len()) {
        segments.push((data.len(), 0));
    }
    segments
}

fn is_sparse_worthy(data: &[u8], segments: &[(usize, usize)]) -> bool {
    let stored: usize = segments.iter().map(|(_, n)| *n).sum();
    stored < data.len()
}

fn write_sparse_map_entry(
    block: &mut [u8],
    index: usize,
    base: usize,
    offset: usize,
    numbytes: usize,
) {
    let at = base + index * 24;
    write_octal(block, at, 12, offset as u64);
    write_octal(block, at + 12, 12, numbytes as u64);
}

fn append_sparse_file(
    out: &mut Vec<u8>,
    name: &str,
    meta: &FileMeta,
    data: &[u8],
    segments: &[(usize, usize)],
) {
    let stored: usize = segments.iter().map(|(_, n)| *n).sum();
    if name.len() > 100 {
        append_long_name(out, name, meta, b'L');
    }
    let mut header = base_header(name, meta, stored as u64, b'S', true);
    let in_header = segments.len().min(4);
    for (i, (off, len)) in segments.iter().take(in_header).enumerate() {
        write_sparse_map_entry(&mut header, i, 386, *off, *len);
    }
    let mut rest = if segments.len() > 4 {
        segments[4..].to_vec()
    } else {
        Vec::new()
    };
    header[482] = u8::from(!rest.is_empty());
    write_octal(&mut header, 483, 12, data.len() as u64);
    finish_checksum(&mut header);
    out.extend_from_slice(&header);
    while !rest.is_empty() {
        let mut ext = [0u8; BLOCK];
        let take = rest.len().min(21);
        for (i, (off, len)) in rest.iter().take(take).enumerate() {
            write_sparse_map_entry(&mut ext, i, 0, *off, *len);
        }
        let remaining = rest.len() - take;
        ext[504] = u8::from(remaining > 0);
        out.extend_from_slice(&ext);
        rest.drain(..take);
    }
    let mut payload = Vec::new();
    for (off, len) in segments {
        payload.extend_from_slice(&data[*off..*off + *len]);
    }
    let plen = payload.len();
    out.extend_from_slice(&payload);
    pad_block(out, plen);
}

/// What has to be remembered between the members of a new archive.
struct Creation<'a> {
    program: &'a str,
    /// The archive itself, if it exists already.
    archive: Option<(u64, u64)>,
    /// First stored name of each file that has more than one.
    links: std::collections::HashMap<(u64, u64), String>,
    /// Set when a file was written to while it was read.
    changed: std::cell::Cell<bool>,
}

impl<'a> Creation<'a> {
    fn new(program: &'a str, archive: &str) -> Self {
        use std::os::fd::AsFd;
        use std::os::unix::fs::MetadataExt;
        let archive = if archive == "-" {
            let stdout = io::stdout().as_fd().try_clone_to_owned();
            stdout.and_then(|fd| File::from(fd).metadata())
        } else {
            fs::metadata(archive)
        };
        Creation {
            program,
            archive: archive.ok().map(|meta| (meta.dev(), meta.ino())),
            links: std::collections::HashMap::new(),
            changed: std::cell::Cell::new(false),
        }
    }

    /// The whole content of a file. `before` is what `metadata` said when it was opened.
    fn read_file(
        &self,
        mut file: File,
        before: &fs::Metadata,
        name: &str,
    ) -> Result<Vec<u8>, String> {
        use std::os::unix::fs::MetadataExt;
        let mut data = Vec::new();
        let after = file
            .read_to_end(&mut data)
            .and_then(|_| file.metadata())
            .map_err(|e| format!("{name}: {}", io_message(&e)))?;
        if (after.ctime(), after.ctime_nsec()) != (before.ctime(), before.ctime_nsec()) {
            eprintln!("{}: {name}: file changed as we read it", self.program);
            self.changed.set(true);
        }
        Ok(data)
    }

    fn is_archive(&self, meta: &FileMeta, name: &str) -> bool {
        let same = self.archive == Some(meta.id);
        if same {
            eprintln!(
                "{}: {name}: archive cannot contain itself; not dumped",
                self.program
            );
        }
        same
    }
}

fn append_hard_link(out: &mut Vec<u8>, name: &str, meta: &FileMeta, target: &str) {
    if target.len() > 100 {
        append_long_name(out, target, meta, b'K');
    }
    if name.len() > 100 {
        append_long_name(out, name, meta, b'L');
    }
    let mut header = base_header(name, meta, 0, b'1', false);
    let start = &target.as_bytes()[..target.len().min(100)];
    header[157..157 + start.len()].copy_from_slice(start);
    finish_checksum(&mut header);
    out.extend_from_slice(&header);
}

fn append_regular(out: &mut Vec<u8>, name: &str, meta: &FileMeta, data: &[u8], directory: bool) {
    if name.len() > 100 {
        append_long_name(out, name, meta, b'L');
    }
    let typeflag = if directory { b'5' } else { b'0' };
    let size = if directory { 0 } else { data.len() as u64 };
    let header = base_header(name, meta, size, typeflag, false);
    out.extend_from_slice(&header);
    if !directory {
        out.extend_from_slice(data);
        pad_block(out, data.len());
    }
}

fn open_logical_parent(path: &str) -> Result<(File, std::ffi::OsString, String), String> {
    let p = Path::new(path);
    let mut comps = Vec::new();
    let mut absolute = false;
    for comp in p.components() {
        match comp {
            Component::RootDir => absolute = true,
            Component::CurDir => {}
            Component::Normal(part) => comps.push(part.to_os_string()),
            Component::ParentDir => comps.push(part_parent()),
            Component::Prefix(_) => {
                return Err(format!("{path}: unsupported path prefix"));
            }
        }
    }
    if path.is_empty() {
        return Err(format!("{path}: empty path"));
    }
    // Only "." and "/" have no other component. They name the start directory.
    let last = comps.pop().unwrap_or_else(|| ".".into());
    let start = if absolute {
        open_dir_path(Path::new("/"))?
    } else {
        open_dir_path(Path::new("."))?
    };
    let parent = descend_dirs(&start, &comps, false)?;
    Ok((parent, last, path.to_string()))
}

fn part_parent() -> std::ffi::OsString {
    std::ffi::OsString::from("..")
}

fn metadata_from_open(file: &File, label: &str) -> Result<(FileMeta, fs::Metadata), String> {
    let meta = file
        .metadata()
        .map_err(|e| format!("{label}: {}", io_message(&e)))?;
    use std::os::unix::fs::MetadataExt;
    let mtime = meta.mtime();
    Ok((
        FileMeta {
            id: (meta.dev(), meta.ino()),
            nlink: meta.nlink(),
            mode: u64::from(meta.mode() & 0o7777),
            uid: u64::from(meta.uid()),
            gid: u64::from(meta.gid()),
            mtime,
        },
        meta,
    ))
}

thread_local! {
    /// Set when a file could not be stored. The others still are, as in GNU tar.
    static FILE_FAILED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn report_failed_file(message: &str) {
    let program = program_name();
    let program = program.rsplit('/').next().unwrap_or("tar");
    eprintln!("{program}: {message}");
    FILE_FAILED.set(true);
}

/// Open a file or directory to be archived.
///
/// Opening follows a link and blocks on a FIFO, so anything else is refused
/// before that until this port can store it.
fn open_for_archive(path: &Path, label: &str) -> Result<File, String> {
    let kind = fs::symlink_metadata(path)
        .map_err(|e| format!("{label}: {}", io_message(&e)))?
        .file_type();
    if !kind.is_file() && !kind.is_dir() {
        return Err(format!("{label}: archiving this file type is not supported yet"));
    }
    File::open(path).map_err(|e| format!("{label}: {}", io_message(&e)))
}

fn collect_from_dir(
    creation: &Creation,
    dir: &File,
    logical: &str,
    out_dirs: &mut Vec<(String, FileMeta, bool, Vec<u8>)>,
) -> Result<(), String> {
    let list_path = {
        use std::os::unix::io::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
    };
    let mut entries = Vec::new();
    let rd = fs::read_dir(&list_path).map_err(|e| format!("{logical}: {}", io_message(&e)))?;
    for ent in rd {
        let ent = ent.map_err(|e| format!("{logical}: {}", io_message(&e)))?;
        entries.push(ent.file_name());
    }
    entries.sort();
    for name in entries {
        let child = proc_child(dir, &name);
        let child_logical = format!("{}/{}", logical.trim_end_matches('/'), name.to_string_lossy());
        if name.to_str().is_none() {
            report_failed_file(&format!(
                "{child_logical}: names that are not UTF-8 are not supported yet"
            ));
            continue;
        }
        let opened = match open_for_archive(&child, &child_logical) {
            Ok(file) => file,
            Err(message) => {
                report_failed_file(&message);
                continue;
            }
        };
        let (meta, md) = metadata_from_open(&opened, &child_logical)?;
        if creation.is_archive(&meta, &child_logical) {
            continue;
        }
        if md.is_dir() {
            out_dirs.push((child_logical.clone(), meta, true, Vec::new()));
            if let Err(message) = collect_from_dir(creation, &opened, &child_logical, out_dirs) {
                report_failed_file(&message);
            }
        } else if md.is_file() {
            match creation.read_file(opened, &md, &child_logical) {
                Ok(data) => out_dirs.push((child_logical, meta, false, data)),
                Err(message) => report_failed_file(&message),
            }
        }
    }
    Ok(())
}

fn append_collected(
    creation: &mut Creation,
    out: &mut Vec<u8>,
    name: &str,
    meta: &FileMeta,
    directory: bool,
    data: &[u8],
    sparse: bool,
) {
    let name = stored_name(name);
    let name = name.trim_end_matches('/');
    if directory {
        let dir_name = format!("{name}/");
        append_regular(out, &dir_name, meta, &[], true);
        return;
    }
    if meta.nlink > 1 {
        if let Some(first) = creation.links.get(&meta.id) {
            append_hard_link(out, name, meta, first);
            return;
        }
        creation.links.insert(meta.id, name.to_string());
    }
    if sparse {
        let segments = sparse_segments(data);
        if is_sparse_worthy(data, &segments) {
            append_sparse_file(out, name, meta, data, &segments);
            return;
        }
    }
    append_regular(out, name, meta, data, false);
}

fn append_operand(
    creation: &mut Creation,
    out: &mut Vec<u8>,
    path: &str,
    sparse: bool,
) -> Result<(), String> {
    let (parent, last, logical) = open_logical_parent(path)?;
    let child = proc_child(&parent, &last);
    let opened = open_for_archive(&child, path)?;
    let (meta, md) = metadata_from_open(&opened, path)?;
    if creation.is_archive(&meta, path) {
        return Ok(());
    }
    let mut items = Vec::new();
    if md.is_dir() {
        items.push((logical.clone(), meta, true, Vec::new()));
        if let Err(message) = collect_from_dir(creation, &opened, &logical, &mut items) {
            report_failed_file(&message);
        }
    } else if md.is_file() {
        let data = creation.read_file(opened, &md, path)?;
        items.push((logical, meta, false, data));
    } else {
        return Err(format!("{path}: not a regular file"));
    }
    for (name, meta, directory, data) in &items {
        append_collected(creation, out, name, meta, *directory, data, sparse);
    }
    Ok(())
}

fn finish_archive(out: &mut Vec<u8>) {
    out.extend(std::iter::repeat_n(0u8, BLOCK * 2));
    let record = BLOCK * DEFAULT_BLOCKING_FACTOR;
    let pad = (record - (out.len() % record)) % record;
    out.extend(std::iter::repeat_n(0u8, pad));
}

fn run_create(req: &CreateDeleteRequest, name: &str) -> i32 {
    create_archive(req, name, false)
}

/// Print the names of all members of a new archive, on stderr when the archive
/// itself goes to stdout.
fn print_stored_names(archive: &[u8], to_stderr: bool) -> Result<(), String> {
    for member in scan_raw_members(archive)? {
        if to_stderr {
            print_name(io::stderr(), &member.name)?;
        } else {
            print_name(io::stdout(), &member.name)?;
        }
    }
    Ok(())
}

fn create_archive(req: &CreateDeleteRequest, name: &str, verbose: bool) -> i32 {
    if req.files.is_empty() {
        eprintln!("{name}: Cowardly refusing to create an empty archive");
        eprintln!("{name}: Error is not recoverable: exiting now");
        return 2;
    }
    let mut creation = Creation::new(name, &req.archive);
    let mut out = Vec::new();
    for file in &req.files {
        if let Err(msg) = append_operand(&mut creation, &mut out, file, req.sparse) {
            eprintln!("{name}: {msg}");
            FILE_FAILED.set(true);
        }
    }
    report_removed_prefixes(&req.files, name);
    finish_archive(&mut out);
    let write_result = if req.archive == "-" && io::stdout().is_terminal() {
        eprintln!("{name}: Refusing to write archive contents to terminal (missing -f option?)");
        eprintln!("{name}: Error is not recoverable: exiting now");
        return 2;
    } else if req.archive == "-" {
        io::stdout().write_all(&out)
    } else {
        fs::write(&req.archive, &out)
    };
    let failed = FILE_FAILED.take();
    if let Err(e) = write_result {
        eprintln!("{name}: {}: {}", req.archive, io_message(&e));
        return 2;
    }
    if verbose && let Err(msg) = print_stored_names(&out, req.archive == "-") {
        eprintln!("{name}: {msg}");
        return 2;
    }
    if failed {
        eprintln!("{name}: Exiting with failure status due to previous errors");
        return 2;
    }
    i32::from(creation.changed.get())
}

/// Overwrite a file without emptying it first, as GNU tar does, so that a
/// failed write does not cost the whole archive.
fn overwrite(path: &str, data: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let file = fs::OpenOptions::new().write(true).open(path)?;
    let old_len = usize::try_from(file.metadata()?.len()).unwrap_or(usize::MAX);
    // Only bytes past the old end need new space. Written first, a full disk
    // is noticed while the old members are still untouched.
    let (head, tail) = data.split_at(old_len.min(data.len()));
    file.write_all_at(tail, head.len() as u64)?;
    file.write_all_at(head, 0)?;
    file.set_len(data.len() as u64)
}

fn checksum_ok(block: &[u8]) -> bool {
    if block.len() != BLOCK {
        return false;
    }
    let stored = match parse_octal(block.get(148..156).unwrap_or(&[])) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let sum: u32 = block
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                u32::from(b' ')
            } else {
                u32::from(*b)
            }
        })
        .sum();
    stored == sum as usize
}

/// Bytes of data that follow a header. A hard link has none: some old programs
/// store the size of the linked file there.
fn data_size(block: &[u8]) -> Result<usize, String> {
    if block.get(156) == Some(&b'1') {
        return Ok(0);
    }
    parse_octal(block.get(124..136).unwrap_or(&[]))
}

/// The name in a header. Only a ustar header has a prefix field.
fn header_name(block: &[u8]) -> String {
    let name = field_string(block.get(..100).unwrap_or(&[]));
    let magic = block.get(257..263).unwrap_or(&[]);
    let prefix = field_string(block.get(345..500).unwrap_or(&[]));
    if prefix.is_empty() || magic != b"ustar\0" {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

struct RawMember {
    name: String,
    start: usize,
    end: usize,
    global: bool,
}

fn next_block(data: &[u8], offset: usize) -> Result<&[u8], String> {
    let end = offset
        .checked_add(BLOCK)
        .ok_or_else(|| "archive offset overflow".to_string())?;
    data.get(offset..end)
        .ok_or_else(|| "Unexpected EOF in archive".to_string())
}

fn skip_payload(offset: usize, size: usize, data_len: usize) -> Result<usize, String> {
    let padded = padded_size(size)?;
    let end = offset
        .checked_add(padded)
        .ok_or_else(|| "archive member size overflow".to_string())?;
    if end > data_len {
        return Err("Unexpected EOF in archive".to_string());
    }
    Ok(end)
}

fn scan_raw_members(data: &[u8]) -> Result<Vec<RawMember>, String> {
    let mut members = Vec::new();
    let mut offset = 0usize;
    let mut pending_name: Option<String> = None;
    let mut group_start: Option<usize> = None;
    while offset + BLOCK <= data.len() {
        let block = next_block(data, offset)?;
        if block.iter().all(|b| *b == 0) {
            break;
        }
        if !checksum_ok(block) {
            return Err("Deleting non-header from archive".to_string());
        }
        if group_start.is_none() {
            group_start = Some(offset);
        }
        let typeflag = block.get(156).copied().unwrap_or(b'0');
        let size = data_size(block)?;
        let this_name = header_name(block);
        offset += BLOCK;
        if typeflag == b'L' || typeflag == b'K' {
            let payload_end = skip_payload(offset, size, data.len())?;
            if typeflag == b'L' {
                let payload = data
                    .get(offset..offset.saturating_add(size))
                    .ok_or_else(|| "Unexpected EOF in archive".to_string())?;
                let end = payload.iter().position(|b| *b == 0).unwrap_or(payload.len());
                pending_name = Some(String::from_utf8_lossy(&payload[..end]).into_owned());
            }
            offset = payload_end;
            continue;
        }
        if typeflag == b'x' || typeflag == b'g' {
            let payload_end = skip_payload(offset, size, data.len())?;
            if typeflag == b'x' {
                pending_name = pax_member_name(&data[offset..offset + size])?.or(pending_name);
            }
            offset = payload_end;
            if typeflag == b'g' {
                members.push(RawMember {
                    name: this_name,
                    start: group_start.unwrap_or(offset),
                    end: offset,
                    global: true,
                });
                group_start = None;
            }
            continue;
        }
        let name = pending_name.take().unwrap_or(this_name);
        if typeflag == b'S' {
            let mut extended = block.get(482).copied().unwrap_or(0) != 0;
            while extended {
                let ext = next_block(data, offset)?;
                extended = ext.get(504).copied().unwrap_or(0) != 0;
                offset += BLOCK;
            }
        }
        offset = skip_payload(offset, size, data.len())?;
        members.push(RawMember {
            name,
            start: group_start.unwrap_or(0),
            end: offset,
            global: false,
        });
        group_start = None;
    }
    Ok(members)
}

/// True for the member itself and, as in GNU tar, for everything below it.
/// `d` and `./d` are different names, as in GNU tar.
fn names_match(member: &str, wanted: &str) -> bool {
    let a = member.trim_end_matches('/');
    let b = wanted.trim_end_matches('/');
    // "" and "/" name no member. They must not match every absolute name.
    !b.is_empty()
        && a.strip_prefix(b)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn run_delete(req: &CreateDeleteRequest, name: &str) -> i32 {
    if req.archive == "-" {
        eprintln!("{name}: Cannot delete from stdin");
        return 2;
    }
    let data = match fs::read(&req.archive) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{name}: {}: Cannot open: {}", req.archive, io_message(&e));
            eprintln!("{name}: Error is not recoverable: exiting now");
            return 2;
        }
    };
    let members = match scan_raw_members(&data) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("{name}: {msg}");
            eprintln!("{name}: Error is not recoverable: exiting now");
            return 2;
        }
    };
    let mut missing = false;
    for wanted in &req.files {
        if !members
            .iter()
            .any(|m| !m.global && names_match(&m.name, wanted))
        {
            eprintln!("{name}: {wanted}: Not found in archive");
            missing = true;
        }
    }
    let mut out = Vec::new();
    let mut dropped = false;
    for member in &members {
        let drop = !member.global
            && req
                .files
                .iter()
                .any(|wanted| names_match(&member.name, wanted));
        if drop {
            dropped = true;
            continue;
        }
        if let Some(chunk) = data.get(member.start..member.end) {
            out.extend_from_slice(chunk);
        }
    }
    finish_archive(&mut out);
    // With nothing to delete the file stays as it is. It may not even be an
    // archive: a file shorter than one block has no members either.
    if dropped && let Err(e) = overwrite(&req.archive, &out) {
        eprintln!("{name}: {}: {}", req.archive, io_message(&e));
        return 2;
    }
    if missing { 2 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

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

    #[test]
    fn names_are_printed_on_one_line() {
        assert_eq!(quote_name("a\nb\t\\c\u{1}\u{e4}", false), "a\\nb\\t\\\\c\\001\\303\\244");
        assert_eq!(quote_name("\u{e4} b", true), "\u{e4} b");
    }

    #[test]
    fn a_pipe_is_extracted_with_verbose_output_too() {
        let dir = temp_dir();
        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(&well_formed_2560()).unwrap();
        drop(writer);
        let req = ArchiveRequest {
            mode: Mode::ExtractVerbose,
            archive: format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&reader)),
            blocking_factor: DEFAULT_BLOCKING_FACTOR,
        };
        assert_eq!(run_archive(&req, "tar", &dir), 0);
        assert_eq!(fs::read(dir.join("hello.txt")).unwrap(), b"hello\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verbose_is_found_among_short_options() {
        let wants = |line: &str| {
            let args: Vec<String> = line.split(' ').map(str::to_string).collect();
            wants_verbose(&args)
        };
        assert!(wants("tar -xvf a.tar"));
        assert!(wants("tar -c --verbose -f a.tar x"));
        assert!(!wants("tar -xfv"));
        assert!(!wants("tar -cf v.tar v"));
    }

    fn temp_dir() -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("tar-rs-short-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn options_end_at_two_dashes() {
        let help = |line: &str| {
            let args: Vec<String> = line.split(' ').map(str::to_string).collect();
            has_option(&args, "--help")
        };
        assert!(help("x -c --help"));
        assert!(!help("x -c -- --help"));
    }

    #[test]
    fn a_failed_write_is_an_exit_status() {
        assert_eq!(print_text(Vec::new(), "text"), 0);
        // A slice that is too short stands for a full device.
        assert_eq!(print_text([0u8; 2].as_mut_slice(), "text"), 2);
    }

    fn octal_field(value: usize, width: usize) -> Vec<u8> {
        let mut text = format!("{value:o}");
        while text.len() + 1 < width {
            text.insert(0, '0');
        }
        let mut out = text.into_bytes();
        out.push(0);
        while out.len() < width {
            out.push(0);
        }
        out.truncate(width);
        out
    }

    fn header(name: &str, data_len: usize, typeflag: u8) -> [u8; BLOCK] {
        let mut block = [0u8; BLOCK];
        let name_bytes = name.as_bytes();
        block[..name_bytes.len()].copy_from_slice(name_bytes);
        block[100..108].copy_from_slice(&octal_field(0o644, 8));
        block[108..116].copy_from_slice(&octal_field(0, 8));
        block[116..124].copy_from_slice(&octal_field(0, 8));
        block[124..136].copy_from_slice(&octal_field(data_len, 12));
        block[136..148].copy_from_slice(&octal_field(0, 12));
        block[156] = typeflag;
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
        for b in &mut block[148..156] {
            *b = b' ';
        }
        let sum: u32 = block.iter().map(|b| *b as u32).sum();
        let chk = octal_field(sum as usize, 8);
        block[148..156].copy_from_slice(&chk);
        block
    }

    fn append_member(archive: &mut Vec<u8>, name: &str, data: &[u8]) {
        archive.extend_from_slice(&header(name, data.len(), b'0'));
        archive.extend_from_slice(data);
        let pad = (BLOCK - (data.len() % BLOCK)) % BLOCK;
        archive.extend(std::iter::repeat_n(0u8, pad));
    }

    fn read_archive(reader: &mut dyn Read, blocking_factor: usize) -> Result<Vec<Member>, String> {
        read_members(reader, blocking_factor, true)
    }

    #[test]
    fn a_list_does_not_keep_the_data() {
        let mut archive = Vec::new();
        append_member(&mut archive, "a", &[b'x'; 600]);
        append_member(&mut archive, "b", b"1");
        let members = read_members(&mut archive.as_slice(), 1, false).unwrap();
        let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert!(members.iter().all(|m| m.data.capacity() == 0));
    }

    fn well_formed_2560() -> Vec<u8> {
        let mut archive = Vec::new();
        append_member(&mut archive, "hello.txt", b"hello\n");
        archive.extend(std::iter::repeat_n(0u8, BLOCK * 2));
        assert!(archive.len() <= 2560);
        archive.resize(2560, 0);
        archive
    }

    #[test]
    fn short_2560_byte_archive_lists_without_out_of_bounds_index() {
        let archive = well_formed_2560();
        assert_eq!(archive.len(), 2560);
        let mut cursor = std::io::Cursor::new(archive);
        let members = read_archive(&mut cursor, DEFAULT_BLOCKING_FACTOR).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].name, "hello.txt");
        assert_eq!(members[0].data, b"hello\n");
    }

    #[test]
    fn short_2560_byte_archive_extracts_cleanly() {
        let dir = temp_dir();
        let archive_path = dir.join("short2560.tar");
        fs::write(&archive_path, well_formed_2560()).unwrap();
        let req = ArchiveRequest {
            mode: Mode::Extract,
            archive: archive_path.to_string_lossy().into_owned(),
            blocking_factor: DEFAULT_BLOCKING_FACTOR,
        };
        let code = run_archive(&req, "tar", &dir);
        assert_eq!(code, 0);
        assert_eq!(fs::read(dir.join("hello.txt")).unwrap(), b"hello\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_2560_byte_archive_errors_cleanly() {
        let mut archive = Vec::new();
        archive.extend_from_slice(&header("big.txt", 4000, b'0'));
        archive.extend(std::iter::repeat_n(b'x', 2560 - BLOCK));
        assert_eq!(archive.len(), 2560);
        let mut cursor = std::io::Cursor::new(archive);
        let err = read_archive(&mut cursor, DEFAULT_BLOCKING_FACTOR).unwrap_err();
        assert!(err.contains("Unexpected EOF"), "{err}");
    }

    #[test]
    fn partial_block_does_not_index_past_received_bytes() {
        let mut archive = well_formed_2560();
        archive.truncate(600);
        let mut cursor = std::io::Cursor::new(archive);
        let err = read_archive(&mut cursor, DEFAULT_BLOCKING_FACTOR).unwrap_err();
        assert!(err.contains("Unexpected EOF"), "{err}");
    }

    #[test]
    fn reading_stops_at_the_end_marker() {
        let mut archive = Vec::new();
        append_member(&mut archive, "a", b"1");
        archive.extend([0u8; BLOCK]);
        append_member(&mut archive, "b", b"2");
        archive.extend(b"trailing garbage");
        let members = read_archive(&mut archive.as_slice(), 1).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].name, "a");
    }

    #[test]
    fn intact_members_of_a_damaged_archive_are_kept() {
        let mut archive = Vec::new();
        for name in ["a", "b", "c", "d"] {
            append_member(&mut archive, name, &[b'x'; 600]);
        }
        let read = |archive: &[u8]| {
            let members = read_archive(&mut { archive }, 1).unwrap();
            let names: Vec<String> = members.into_iter().map(|m| m.name).collect();
            (names.concat(), DAMAGE.take())
        };
        let cut = || Some("Unexpected EOF in archive".to_string());
        assert_eq!(read(&archive), ("abcd".to_string(), None));
        // Every member has three blocks. The cuts are in the data and in a header.
        assert_eq!(read(&archive[..BLOCK * 8 + 7]), ("ab".to_string(), cut()));
        assert_eq!(read(&archive[..BLOCK * 6 + 7]), ("ab".to_string(), cut()));
        archive[BLOCK * 3] ^= 1;
        let skipped = Some("Skipping to next header".to_string());
        assert_eq!(read(&archive), ("acd".to_string(), skipped));
        archive[0] ^= 1;
        assert_eq!(read(&archive).0, "cd");
        let (names, damage) = read(&[b'x'; BLOCK * 2]);
        assert_eq!(names, "");
        assert!(damage.unwrap().contains("does not look like a tar archive"));
    }

    #[test]
    fn empty_file_is_not_an_archive() {
        let err = read_archive(&mut io::empty(), 1).unwrap_err();
        assert!(err.contains("does not look like a tar archive"), "{err}");
    }

    #[test]
    fn header_without_its_member_is_an_unexpected_end() {
        let mut archive = Vec::new();
        archive.extend(header("././@LongLink", 5, b'L'));
        assert!(read_archive(&mut archive.as_slice(), 1).is_err());
        archive.extend([b'n'; BLOCK]);
        assert!(read_archive(&mut archive.as_slice(), 1).is_err());
    }

    /// A header with data for the next member, followed by the member "a".
    fn with_header(typeflag: u8, data: &[u8]) -> Vec<u8> {
        let mut archive = header("extra", data.len(), typeflag).to_vec();
        archive.extend(data);
        pad_block(&mut archive, data.len());
        append_member(&mut archive, "a", b"1");
        archive
    }

    #[test]
    fn extended_headers_describe_the_next_member() {
        for (typeflag, data, name) in [
            (b'K', "target", "a"),
            (b'g', "17 comment=12345\n", "a"),
            (b'x', "13 mtime=1.5\n10 path=b\n", "b"),
            (b'x', "16 SCHILY.dev=3\n", "a"),
            (b'x', "21 hdrcharset=BINARY\n", "a"),
            (b'x', "", "a"),
        ] {
            let archive = with_header(typeflag, data.as_bytes());
            let members = read_archive(&mut archive.as_slice(), 1).unwrap();
            assert_eq!(members.len(), 1, "{data}");
            assert_eq!(members[0].name, name, "{data}");
        }
        for (typeflag, data, message) in [
            (b'x', "10 size=5\n", "'size' is not supported yet"),
            (b'g', "10 path=b\n", "'path' is not supported yet"),
            (b'x', "22 GNU.sparse.major=1\n", "'GNU.sparse.major' is not supported yet"),
        ] {
            let archive = with_header(typeflag, data.as_bytes());
            let err = read_archive(&mut archive.as_slice(), 1).unwrap_err();
            assert!(err.contains(message), "{data}: {err}");
        }
        // A damaged one does not cost the other members.
        for data in ["99 path=b\n", "3 path=b\n", "0 path=b\n", "path"] {
            let archive = with_header(b'x', data.as_bytes());
            let members = read_archive(&mut archive.as_slice(), 1).unwrap();
            assert_eq!(members[0].name, "a", "{data}");
            assert_eq!(
                DAMAGE.take().unwrap(),
                "Malformed extended header",
                "{data}"
            );
        }
    }

    #[test]
    fn the_file_list_of_an_incremental_directory_is_skipped() {
        let mut archive = header("d/", 4, b'D').to_vec();
        archive.extend(b"Ya\0\0");
        pad_block(&mut archive, 4);
        append_member(&mut archive, "d/a", b"1");
        let members = read_archive(&mut archive.as_slice(), 1).unwrap();
        assert_eq!(members.len(), 2);
        assert!(members[0].directory);
        assert_eq!(members[1].name, "d/a");
    }

    #[test]
    fn a_slash_where_a_long_name_is_cut_off_makes_no_directory() {
        let name = format!("{}/file", "d".repeat(99));
        for data in ["", "text"] {
            let mut archive = header("././@LongLink", name.len(), b'L').to_vec();
            archive.extend(name.as_bytes());
            pad_block(&mut archive, name.len());
            append_member(&mut archive, &name[..100], data.as_bytes());
            let members = read_archive(&mut archive.as_slice(), 1).unwrap();
            assert_eq!(members.len(), 1);
            assert_eq!(
                (members[0].name.as_str(), members[0].directory),
                (name.as_str(), false)
            );
            assert_eq!(members[0].data, data.as_bytes());
        }
    }

    #[test]
    fn member_names_are_read_exactly() {
        // Old GNU headers keep time stamps where ustar keeps the prefix.
        let mut block = header("blank ", 0, b'0');
        block[257..265].copy_from_slice(b"ustar  \0");
        block[345..357].copy_from_slice(&octal_field(0o1234567, 12));
        finish_checksum(&mut block);
        let members = read_archive(&mut block.as_slice(), 1).unwrap();
        assert_eq!(members[0].name, "blank ");

        block[0] = 0xff;
        finish_checksum(&mut block);
        let mut archive = block.to_vec();
        append_member(&mut archive, "other", b"1");
        let members = read_archive(&mut archive.as_slice(), 1).unwrap();
        let members = without_replaced_names(members);
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].name, "other");
        assert!(FILE_FAILED.take());
    }

    #[test]
    fn header_fields_without_a_meaning_are_ignored() {
        // The size of a hard link and the prefix of a header without a magic.
        let mut archive = header("link", 600, b'1').to_vec();
        archive[157] = b'a';
        finish_checksum(&mut archive);
        let mut old = header("old", 0, b'0');
        old[257..265].fill(0);
        old[345] = b'p';
        finish_checksum(&mut old);
        archive.extend(old);
        let members = read_archive(&mut archive.as_slice(), 1).unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].link_target.as_deref(), Some("a"));
        assert_eq!(members[1].name, "old");
        assert_eq!(scan_raw_members(&archive).unwrap()[1].name, "old");
    }

    #[test]
    fn big_numbers_are_read_as_binary() {
        assert_eq!(parse_octal(b"\x80\0\0\x02\0\0\0\0"), Ok(0x2_0000_0000));
        assert!(parse_octal(&[0xff; 12]).is_err());
    }

    #[test]
    fn parse_list_and_extract_options() {
        let list = vec!["tar".to_string(), "-tf".to_string(), "a.tar".to_string()];
        let parsed = parse_archive_args(&list).unwrap();
        assert_eq!(parsed.mode, Mode::List);
        assert_eq!(parsed.archive, "a.tar");
        assert_eq!(parsed.blocking_factor, 20);

        let extract = vec!["tar".to_string(), "-xf".to_string(), "a.tar".to_string()];
        let parsed = parse_archive_args(&extract).unwrap();
        assert_eq!(parsed.mode, Mode::Extract);

        let stub = vec![
            "tar".to_string(),
            "--definitely-not-a-real-flag".to_string(),
        ];
        assert!(parse_archive_args(&stub).is_none());
    }

    #[test]
    fn archive_options_do_what_they_say_or_are_refused() {
        let parse = |line: &str| {
            let args: Vec<String> = line.split(' ').map(str::to_string).collect();
            parse_archive_args(&args)
        };
        assert_eq!(parse("tar --get -f a.tar").unwrap().mode, Mode::Extract);
        assert_eq!(parse("tar -xvf a.tar").unwrap().archive, "a.tar");
        for line in [
            "tar -t member -f a.tar",
            "tar -x a.tar",
            "tar -t -x -f a.tar",
            "tar -xtf a.tar",
            "tar -tf a.tar -f b.tar",
            "tar -t --file=a.tar -fb.tar",
            "tar -tvf a.tar",
            "tar -tf a.tar --blocking-factor=abc",
            "tar -tf a.tar --blocking-factor=0",
            "tar -tf a.tar --blocking-factor=99999999999999",
        ] {
            assert!(parse(line).is_none(), "{line}");
        }
        assert_eq!(parse("tar -x -xf a.tar").unwrap().mode, Mode::Extract);
        let two: Vec<String> = ["tar", "-cf", "a.tar", "-f", "b.tar", "x"]
            .map(String::from)
            .into();
        assert!(parse_create_or_delete(&two).is_none());
    }

    #[test]
    fn delete_removes_sparse_member_and_keeps_the_rest() {
        let dir = temp_dir();
        let sparse = dir.join("sparse.bin");
        {
            let mut file = File::create(&sparse).unwrap();
            for i in 0..5u64 {
                use std::io::{Seek, SeekFrom};
                file.seek(SeekFrom::Start(i * 256 * 4096)).unwrap();
                file.write_all(&vec![0x5a ^ (i as u8); 4096]).unwrap();
            }
        }
        let keep = dir.join("keep.txt");
        fs::write(&keep, b"keep\n").unwrap();
        let archive = dir.join("sparse.tar");
        let create = CreateDeleteRequest {
            delete: false,
            archive: archive.to_string_lossy().into_owned(),
            sparse: true,
            files: vec![
                sparse.to_string_lossy().into_owned(),
                keep.to_string_lossy().into_owned(),
            ],
        };
        assert_eq!(run_create(&create, "tar"), 0);
        let before = fs::read(&archive).unwrap();
        assert_eq!(before[156], b'S');
        assert_eq!(before[482], 1);
        let listed = read_archive(&mut before.as_slice(), DEFAULT_BLOCKING_FACTOR).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(extract_archive_member(&dir, &listed[0]).is_err());

        let parsed = parse_create_or_delete(&[
            "tar".to_string(),
            "--delete".to_string(),
            "-f".to_string(),
            archive.to_string_lossy().into_owned(),
            stored_name(&sparse.to_string_lossy()),
        ])
        .unwrap();
        assert!(parsed.delete);
        assert_eq!(run_delete(&parsed, "tar"), 0);
        let after = fs::read(&archive).unwrap();
        let members = scan_raw_members(&after).unwrap();
        assert!(members.iter().all(|m| !names_match(&m.name, &sparse.to_string_lossy())));
        assert!(members.iter().any(|m| m.name.ends_with("keep.txt")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sparse_areas_start_and_end_on_blocks() {
        let mut data = vec![0u8; 5000];
        data[0] = b'x';
        data[4999] = b'y';
        assert_eq!(sparse_segments(&data), [(0, 512), (4608, 392)]);
        data[4999] = 0;
        assert_eq!(sparse_segments(&data), [(0, 512), (5000, 0)]);
        assert_eq!(sparse_segments(&[0; 5000]), [(5000, 0)]);
    }

    #[test]
    fn numbers_too_big_for_octal_are_written_as_binary() {
        assert_eq!(octal_bytes(0o7777777, 8), b"7777777\0");
        assert_eq!(octal_bytes(0o10000000, 8), b"\x80\0\0\0\0\x20\0\0");
        assert_eq!(octal_bytes(0x2_0000_0000, 12), b"\x80\0\0\0\0\0\0\x02\0\0\0\0");
    }

    #[test]
    fn files_that_cannot_be_stored_do_not_stop_the_others() {
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_dir();
        let src = dir.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a"), b"1").unwrap();
        fs::write(src.join(std::ffi::OsStr::from_bytes(b"\xff")), b"1").unwrap();
        std::os::unix::fs::symlink("a", src.join("link")).unwrap();
        fs::write(src.join("z"), b"1").unwrap();
        let archive = dir.join("a.tar");
        let create = |names: &[&str]| {
            let create = CreateDeleteRequest {
                delete: false,
                archive: archive.to_string_lossy().into_owned(),
                sparse: false,
                files: names
                    .iter()
                    .map(|name| dir.join(name).to_string_lossy().into_owned())
                    .collect(),
            };
            let status = run_create(&create, "tar");
            (status, scan_raw_members(&fs::read(&archive).unwrap()).unwrap().len())
        };
        // The directory, "a" and "z", then "a" once more.
        assert_eq!(create(&["src", "missing", "src/link", "src/a"]), (2, 4));
        assert_eq!(create(&["src/a"]), (0, 1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_fails_or_changes_while_it_is_read_is_reported() {
        let dir = temp_dir();
        let path = dir.join("f");
        let creation = Creation::new("tar", "none");
        let writer = File::create(&path).unwrap();
        let before = writer.metadata().unwrap();
        assert!(
            creation
                .read_file(writer, &before, "f")
                .unwrap_err()
                .starts_with("f: ")
        );

        fs::write(&path, b"1").unwrap();
        let open = || (File::open(&path).unwrap(), fs::metadata(&path).unwrap());
        let (file, before) = open();
        assert_eq!(creation.read_file(file, &before, "f").unwrap(), b"1");
        assert!(!creation.changed.get());
        // Another change time stands for a file that was written to.
        let other = fs::metadata("/proc/self").unwrap();
        assert_eq!(creation.read_file(open().0, &other, "f").unwrap(), b"1");
        assert!(creation.changed.get());
        let _ = fs::remove_dir_all(&dir);
    }

    fn open_dir_for_test(path: &Path) -> File {
        File::open(path).unwrap()
    }

    #[test]
    fn stored_names_cannot_lead_out_of_the_destination() {
        for (path, prefix, name) in [
            ("a/b", "", "a/b"),
            ("./a", "", "./a"),
            ("/a", "/", "a"),
            ("//a//b", "//", "a//b"),
            ("../a", "../", "a"),
            ("a/../../b", "a/../../", "b"),
            ("..a/b..", "", "..a/b.."),
            ("a/..", "a/..", "."),
            ("/", "/", "."),
        ] {
            assert_eq!(split_unsafe_prefix(path).0, prefix, "{path}");
            assert_eq!(stored_name(path), name, "{path}");
        }
    }

    #[test]
    fn a_file_is_stored_without_a_slash_at_the_end() {
        let dir = temp_dir();
        fs::write(dir.join("a"), b"1").unwrap();
        let archive = dir.join("a.tar");
        let create = CreateDeleteRequest {
            delete: false,
            archive: archive.to_string_lossy().into_owned(),
            sparse: false,
            files: vec![format!("{}/a/", dir.display())],
        };
        assert_eq!(run_create(&create, "tar"), 0);
        let members = scan_raw_members(&fs::read(&archive).unwrap()).unwrap();
        assert!(members[0].name.ends_with("/a"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dates_before_1970_are_stored() {
        let dir = temp_dir();
        let file = File::create(dir.join("a")).unwrap();
        let old = std::time::UNIX_EPOCH - std::time::Duration::from_secs(315_622_800);
        file.set_modified(old).unwrap();
        let (meta, _) = metadata_from_open(&file, "a").unwrap();
        let block = base_header("a", &meta, 0, b'0', false);
        let expected = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xed, 0x2f, 0xfa, 0x70];
        assert_eq!(block[136..148], expected);
        let _ = fs::remove_dir_all(&dir);
    }

    fn make_long_tree(base: &Path) -> (String, Vec<u8>) {
        let root = open_dir_for_test(base);
        let mut current = root;
        let mut logical = base.to_string_lossy().into_owned();
        for _ in 0..28 {
            let name = "n".repeat(180);
            let child = proc_child(&current, std::ffi::OsStr::new(&name));
            fs::create_dir(&child).unwrap();
            current = File::open(&child).unwrap();
            logical.push('/');
            logical.push_str(&name);
        }
        let file_path = proc_child(&current, std::ffi::OsStr::new("payload.txt"));
        fs::write(&file_path, b"long-path\n").unwrap();
        logical.push_str("/payload.txt");
        assert!(logical.len() > 4096, "logical path length {}", logical.len());
        (logical, b"long-path\n".to_vec())
    }

    fn delete(archive: &Path, wanted: &str) -> i32 {
        let req = CreateDeleteRequest {
            delete: true,
            archive: archive.to_string_lossy().into_owned(),
            sparse: false,
            files: vec![wanted.to_string()],
        };
        run_delete(&req, "tar")
    }

    #[test]
    fn delete_without_a_match_leaves_the_file_alone() {
        let dir = temp_dir();
        let note = dir.join("note.txt");
        fs::write(&note, b"not an archive\n").unwrap();
        assert_eq!(delete(&note, "a"), 2);
        assert_eq!(fs::read(&note).unwrap(), b"not an archive\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_of_a_directory_takes_its_contents() {
        let dir = temp_dir();
        let path = dir.join("d.tar");
        let mut archive = header("d/", 0, b'5').to_vec();
        append_member(&mut archive, "d/f", b"1");
        append_member(&mut archive, "dd", b"2");
        fs::write(&path, &archive).unwrap();
        assert_eq!(delete(&path, "d"), 0);
        let members = scan_raw_members(&fs::read(&path).unwrap()).unwrap();
        let names: Vec<_> = members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["dd"]);
        assert!(!names_match("/abs/f", "/") && !names_match("/abs/f", ""));
        assert!(!names_match("./d/f", "d") && !names_match("f", "./f"));
        assert!(names_match("./d/f", "./d/") && names_match("./d/f", "."));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_goes_by_the_name_in_a_pax_header() {
        let long = "n".repeat(150);
        let mut archive = Vec::new();
        for (record, name) in [
            (format!("160 path={long}\n"), &long[..100]),
            (
                "24 GNU.sparse.name=hole\n".to_string(),
                "GNUSparseFile.1/hole",
            ),
        ] {
            archive.extend(header("PaxHeaders/x", record.len(), b'x'));
            archive.extend(record.as_bytes());
            pad_block(&mut archive, record.len());
            append_member(&mut archive, name, b"text");
        }
        let names: Vec<String> = scan_raw_members(&archive)
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, [long.as_str(), "hole"]);

        let archive = with_header(b'x', b"10 size=5\n");
        assert!(scan_raw_members(&archive).err().unwrap().contains("'size'"));
    }

    #[test]
    fn overwriting_works_for_longer_and_shorter_data() {
        let dir = temp_dir();
        let path = dir.join("a");
        let name = path.to_string_lossy();
        for (old, new) in [("123456", "ab"), ("12", "abcdef"), ("123", "")] {
            fs::write(&path, old).unwrap();
            overwrite(&name, new.as_bytes()).unwrap();
            assert_eq!(fs::read(&path).unwrap(), new.as_bytes());
        }
        assert!(overwrite("/dev/full", b"a").is_err());
        assert!(overwrite(&dir.join("missing").to_string_lossy(), b"a").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    fn read_long_file(path: &str) -> Vec<u8> {
        let (parent, last, _) = open_logical_parent(path).unwrap();
        let child = proc_child(&parent, &last);
        fs::read(child).unwrap()
    }

    #[test]
    fn long_path_beyond_path_max_creates_and_extracts() {
        let dir = temp_dir();
        let source = dir.join("src");
        fs::create_dir(&source).unwrap();
        let (logical, payload) = make_long_tree(&source);
        let archive = dir.join("long.tar");
        let create = CreateDeleteRequest {
            delete: false,
            archive: archive.to_string_lossy().into_owned(),
            sparse: false,
            files: vec![source.to_string_lossy().into_owned()],
        };
        assert_eq!(run_create(&create, "tar"), 0);

        let bytes = fs::read(&archive).unwrap();
        let mut cursor = std::io::Cursor::new(bytes);
        let members = read_archive(&mut cursor, DEFAULT_BLOCKING_FACTOR).unwrap();
        assert!(
            members.iter().any(|m| m.name.len() > 4096 && m.data == payload),
            "archive should contain the long member"
        );

        let dest = dir.join("out");
        fs::create_dir(&dest).unwrap();
        let req = ArchiveRequest {
            mode: Mode::Extract,
            archive: archive.to_string_lossy().into_owned(),
            blocking_factor: DEFAULT_BLOCKING_FACTOR,
        };
        assert_eq!(run_archive(&req, "tar", &dest), 0);
        let found = members
            .iter()
            .find(|m| m.name.len() > 4096 && m.data == payload)
            .unwrap()
            .name
            .clone();
        let extracted_file = dest.join(found.trim_start_matches('/'));
        assert_eq!(read_long_file(&extracted_file.to_string_lossy()), payload);
        let _ = logical;
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hard_links_are_stored_once_and_extracted_as_links() {
        use std::os::unix::fs::MetadataExt;
        let dir = temp_dir();
        let src = dir.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a"), b"data").unwrap();
        fs::hard_link(src.join("a"), src.join("b")).unwrap();
        let archive = dir.join("a.tar");
        let create = CreateDeleteRequest {
            delete: false,
            archive: archive.to_string_lossy().into_owned(),
            sparse: false,
            files: vec![src.to_string_lossy().into_owned()],
        };
        assert_eq!(run_create(&create, "tar"), 0);
        let bytes = fs::read(&archive).unwrap();
        let members = read_archive(&mut bytes.as_slice(), DEFAULT_BLOCKING_FACTOR).unwrap();
        assert_eq!(members[2].link_target.as_ref(), Some(&members[1].name));

        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        let extracted = |name: &str| out.join(name.trim_start_matches('/'));
        // Twice: the second time every name exists already.
        for _ in 0..2 {
            for member in &members {
                extract_archive_member(&out, member).unwrap();
            }
            let a = fs::metadata(extracted(&members[1].name)).unwrap();
            let b = fs::metadata(extracted(&members[2].name)).unwrap();
            assert_eq!((a.ino(), a.len(), a.nlink()), (b.ino(), 4, 2));
        }
        // A separate file replaces one name and leaves the other alone.
        let mut b = Vec::new();
        append_member(&mut b, &members[2].name, b"new");
        let b = read_archive(&mut b.as_slice(), 1).unwrap();
        extract_archive_member(&out, &b[0]).unwrap();
        assert_eq!(fs::read(extracted(&members[1].name)).unwrap(), b"data");
        assert_eq!(fs::read(extracted(&members[2].name)).unwrap(), b"new");
        let root = File::open(&out).unwrap();
        for target in ["", "missing", "../a.tar"] {
            let result = extract_hard_link(&root, &out.join("x"), "x", target);
            assert!(result.is_err(), "{target}");
        }
        assert!(!out.join("x").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hard_link_can_have_a_long_target() {
        use std::os::unix::fs::MetadataExt;
        let dir = temp_dir();
        for length in [99, 100, 101, 250] {
            let target = "t".repeat(length);
            fs::write(dir.join(&target), b"data").unwrap();
            let (meta, _) = metadata_from_open(&File::open(&dir).unwrap(), "d").unwrap();
            let mut gnu = Vec::new();
            append_hard_link(&mut gnu, "link", &meta, &target);
            let record = format!(" linkpath={target}\n");
            let mut pax = with_header(b'x', format!("{}{record}", record.len() + 3).as_bytes());
            pax.truncate(BLOCK * 2);
            pax.extend(header("link", 0, b'1'));
            for archive in [gnu, pax] {
                let mut archive = archive.as_slice();
                let members = read_archive(&mut archive, 1).unwrap();
                assert_eq!(members[0].link_target.as_deref(), Some(target.as_str()));
                extract_archive_member(&dir, &members[0]).unwrap();
                assert_eq!(fs::metadata(dir.join("link")).unwrap().nlink(), 2);
                fs::remove_file(dir.join("link")).unwrap();
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_archive_does_not_contain_itself() {
        let dir = temp_dir();
        fs::write(dir.join("a"), b"data").unwrap();
        let archive = dir.join("a.tar");
        let create = CreateDeleteRequest {
            delete: false,
            archive: archive.to_string_lossy().into_owned(),
            sparse: false,
            files: vec![dir.to_string_lossy().into_owned()],
        };
        for _ in 0..2 {
            assert_eq!(run_create(&create, "tar"), 0);
            let members = scan_raw_members(&fs::read(&archive).unwrap()).unwrap();
            assert_eq!(members.len(), 2);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
