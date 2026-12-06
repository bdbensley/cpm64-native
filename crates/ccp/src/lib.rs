//! CCP (Console Command Processor) for the native 64-bit CP/M OS.
//!
//! The CCP is the command-line shell. It is generic over a [`System`]
//! trait (implemented by the kernel on top of the BDOS), so it can be
//! host-tested with a fake system.
//!
//! Built-ins: DIR, ERA, REN, TYPE, SAVE, USER, DRIVES, drive
//! switching (`B:`), and BYE (v1 extension: clean shutdown).
//! Anything else is run as a native program: the name as given,
//! then `<name>.BIN`. Drive letters run A:-Z:; switching to a
//! drive that is not installed reports `No drive X:` and leaves
//! the current drive unchanged. Drive prefixes on file arguments
//! (`DIR B:`, `TYPE B:FILE.TXT`, `B:HELLO`) act on that drive
//! without changing the current one.
//!
//! Programs are stored without an extension (e.g. `HELLO`) or as
//! `.BIN` (e.g. `HELLO.BIN`). Unknown commands print `?<cmd>` like
//! real CP/M.

#![no_std]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Error running a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramError {
    NotFound,
    LoadFailed,
}

/// What the CCP should do after a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcpAction {
    Continue,
    Exit,
}

/// The OS services the CCP needs. The kernel implements this on top of
/// the BDOS (file ops) and the program loader (run_program/save_memory).
pub trait System {
    fn print_str(&mut self, s: &str);
    fn print_char(&mut self, ch: u8);
    /// Read a line from the console (backspace + echo handled), without
    /// the trailing CR. Returns the number of bytes placed in `buf`.
    fn read_line(&mut self, buf: &mut [u8]) -> usize;
    /// List files matching `pattern` (None = "*.*") on `drive`
    /// (None = current). Returns the filenames found.
    fn dir(&mut self, drive: Option<u8>, pattern: Option<&str>) -> Vec<String>;
    /// Delete files matching `pattern` on `drive`. Returns the count.
    fn delete(&mut self, drive: Option<u8>, pattern: &str) -> usize;
    /// Rename `old` to `new` on `drive`.
    fn rename(&mut self, drive: Option<u8>, old: &str, new: &str) -> Result<(), ()>;
    /// Read a whole file. None if not found.
    fn read_file(&mut self, drive: Option<u8>, name: &str) -> Option<Vec<u8>>;
    /// Write (create/replace) a whole file.
    fn write_file(&mut self, drive: Option<u8>, name: &str, data: &[u8]) -> Result<(), ()>;
    fn current_disk(&self) -> u8;
    /// Select a drive (0 = A, ..., 25 = Z). Returns false if the
    /// drive is not installed or cannot be logged in; the current
    /// drive is unchanged then.
    fn set_disk(&mut self, disk: u8) -> bool;
    /// One-line description of a drive slot for the DRIVES command
    /// (backing store + login state), or None if the slot is empty.
    fn drive_line(&mut self, drive: u8) -> Option<String>;
    fn user(&self) -> u8;
    fn set_user(&mut self, user: u8);
    /// Load and run a native program from `drive` (None = current);
    /// `args` is the command tail.
    fn run_program(&mut self, drive: Option<u8>, name: &str, args: &str) -> Result<(), ProgramError>;
    /// SAVE: write `pages` * 256 bytes starting at the program load
    /// address into `name` on `drive`.
    fn save_memory(&mut self, pages: u8, drive: Option<u8>, name: &str) -> Result<(), ()>;
    /// Shut the machine down (BYE).
    fn exit(&mut self);
}

/// Parse an optional drive prefix ("B:") off the front of `s`.
/// Returns (drive, rest). drive is 0-based (0 = A).
fn split_drive(s: &str) -> (Option<u8>, &str) {
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        let c = b[0];
        if c.is_ascii_alphabetic() {
            return (Some(c.to_ascii_uppercase() - b'A'), &s[2..]);
        }
    }
    (None, s)
}

/// Expand a `*` wildcard pattern into a `?` pattern for the BDOS.
/// "*" -> "????????", "*.TXT" -> "????????.TXT", "FOO.*" -> "FOO.???".
fn expand_pattern(pat: &str) -> String {
    let (name, ext) = match pat.split_once('.') {
        Some((n, e)) => (n, e),
        None => (pat, ""),
    };
    let expand = |part: &str, width: usize| -> String {
        if part == "*" {
            "?".repeat(width)
        } else if part.contains('*') {
            // "FO*" -> "FO??????"
            let mut out = String::new();
            for ch in part.chars() {
                if ch == '*' {
                    while out.len() < width {
                        out.push('?');
                    }
                } else {
                    out.push(ch);
                }
            }
            while out.len() < width {
                out.push(' ');
            }
            out.trim_end().to_string()
        } else {
            part.to_string()
        }
    };
    let n = expand(name, 8);
    let e = expand(ext, 3);
    if e.is_empty() {
        n
    } else {
        alloc::format!("{}.{}", n, e)
    }
}

pub struct Ccp<S: System> {
    pub sys: S,
}

impl<S: System> Ccp<S> {
    pub fn new(sys: S) -> Self {
        Self { sys }
    }

    /// Main loop. Never returns (exits via sys.exit()).
    pub fn run(&mut self) -> ! {
        loop {
            let disk = self.sys.current_disk();
            self.sys
                .print_str(&alloc::format!("{}>", (b'A' + disk) as char));
            let mut buf = [0u8; 128];
            let len = self.sys.read_line(&mut buf);
            let line = String::from_utf8_lossy(&buf[..len]).into_owned();
            if self.execute(&line) == CcpAction::Exit {
                self.sys.exit();
            }
        }
    }

    /// Execute one command line. Returns Exit for BYE.
    pub fn execute(&mut self, line: &str) -> CcpAction {
        let line = line.trim();
        if line.is_empty() {
            return CcpAction::Continue;
        }

        // Split into command word and the rest (the tail).
        let (cmd_word, tail) = match line.split_once(|c: char| c.is_whitespace()) {
            Some((w, t)) => (w, t.trim()),
            None => (line, ""),
        };
        let cmd = cmd_word.to_ascii_uppercase();

        // Drive switch: "B:" (a bare drive letter + colon, nothing else).
        if cmd.len() == 2 && cmd.ends_with(':') && cmd.as_bytes()[0].is_ascii_alphabetic() {
            let disk = cmd.as_bytes()[0] - b'A';
            if !self.sys.set_disk(disk) {
                self.sys
                    .print_str(&alloc::format!("No drive {}:\r\n", (b'A' + disk) as char));
            }
            return CcpAction::Continue;
        }

        match cmd.as_str() {
            "DIR" => {
                let (drive, pat) = split_drive(tail);
                let pattern = if pat.is_empty() {
                    None
                } else {
                    Some(expand_pattern(pat))
                };
                let files = self.sys.dir(drive, pattern.as_deref());
                // Classic CP/M DIR: 4 filenames per line.
                let mut col = 0;
                for f in &files {
                    self.sys.print_str(f);
                    self.sys.print_str("  ");
                    col += 1;
                    if col >= 4 {
                        self.sys.print_str("\r\n");
                        col = 0;
                    }
                }
                if col != 0 {
                    self.sys.print_str("\r\n");
                }
                if files.is_empty() {
                    self.sys.print_str("No files\r\n");
                }
            }
            "ERA" => {
                let (drive, pat) = split_drive(tail);
                if pat.is_empty() {
                    self.sys.print_str("No file specified\r\n");
                } else {
                    let pattern = expand_pattern(pat);
                    self.sys.delete(drive, &pattern);
                }
            }
            "REN" => {
                // REN [d:]new=[d:]old (both names on the same drive)
                match tail.split_once('=') {
                    Some((new, old)) => {
                        let (new_drive, new) = split_drive(new.trim());
                        let (old_drive, old) = split_drive(old.trim());
                        let drive = match (new_drive, old_drive) {
                            (Some(a), Some(b)) if a != b => {
                                self.sys.print_str("Rename must stay on one drive\r\n");
                                return CcpAction::Continue;
                            }
                            (Some(a), _) => Some(a),
                            (_, b) => b,
                        };
                        match self.sys.rename(drive, old, new) {
                            Ok(()) => {}
                            Err(()) => self.sys.print_str("File not found\r\n"),
                        }
                    }
                    None => self.sys.print_str("Usage: REN new=old\r\n"),
                }
            }
            "TYPE" => {
                let (drive, name) = split_drive(tail);
                if name.is_empty() {
                    self.sys.print_str("No file specified\r\n");
                } else {
                    match self.sys.read_file(drive, name) {
                        Some(data) => {
                            for &b in &data {
                                self.sys.print_char(b);
                            }
                            self.sys.print_str("\r\n");
                        }
                        None => self.sys.print_str("File not found\r\n"),
                    }
                }
            }
            "SAVE" => {
                // SAVE <pages> [d:]file
                let (pages_s, rest) = match tail.split_once(|c: char| c.is_whitespace()) {
                    Some((p, r)) => (p, r.trim()),
                    None => (tail, ""),
                };
                match pages_s.parse::<u8>() {
                    Ok(pages) => {
                        let (drive, name) = split_drive(rest);
                        if name.is_empty() {
                            self.sys.print_str("No file specified\r\n");
                        } else {
                            match self.sys.save_memory(pages, drive, name) {
                                Ok(()) => {}
                                Err(()) => self.sys.print_str("Save failed\r\n"),
                            }
                        }
                    }
                    Err(_) => self.sys.print_str("Usage: SAVE <pages> file\r\n"),
                }
            }
            "DRIVES" => {
                // List the populated drive-table slots, A: through Z:.
                let current = self.sys.current_disk();
                let mut any = false;
                for drive in 0..26u8 {
                    if let Some(line) = self.sys.drive_line(drive) {
                        any = true;
                        let marker = if drive == current { " (current)" } else { "" };
                        self.sys.print_str(&alloc::format!(
                            "{}: {}{}\r\n",
                            (b'A' + drive) as char,
                            line,
                            marker
                        ));
                    }
                }
                if !any {
                    self.sys.print_str("No drives installed\r\n");
                }
            }
            "USER" => match tail.parse::<u8>() {
                Ok(n) if n <= 15 => self.sys.set_user(n),
                _ => self.sys.print_str("Usage: USER n (0-15)\r\n"),
            },
            "BYE" => {
                return CcpAction::Exit;
            }
            _ => {
                // Try to run it as a program: the name as given, then
                // <name>.BIN. A drive prefix (B:HELLO) loads the
                // program from that drive; the current drive stays.
                // The tail is the program's arguments.
                let (drive, name) = split_drive(cmd_word);
                let args = tail;
                let result = self.sys.run_program(drive, name, args);
                let result = match result {
                    Err(ProgramError::NotFound) => {
                        let bin = alloc::format!("{}.BIN", name);
                        self.sys.run_program(drive, &bin, args)
                    }
                    other => other,
                };
                if result.is_err() {
                    self.sys.print_str(&alloc::format!("?{}\r\n", cmd_word));
                }
            }
        }
        CcpAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec;

    pub struct FakeSystem {
        pub output: Vec<u8>,
        pub input_lines: Vec<String>,
        /// Per-drive file maps (26 slots); `present` marks installed drives.
        pub drives: Vec<BTreeMap<String, Vec<u8>>>,
        pub present: [bool; 26],
        pub disk: u8,
        pub user: u8,
        pub ran: Vec<(String, String)>,
        pub exited: bool,
        /// bytes at the "program load address" (for SAVE).
        pub program_mem: Vec<u8>,
    }

    impl FakeSystem {
        pub fn new() -> Self {
            let mut present = [false; 26];
            present[0] = true; // A:
            present[1] = true; // B:
            Self {
                output: Vec::new(),
                input_lines: Vec::new(),
                drives: (0..26).map(|_| BTreeMap::new()).collect(),
                present,
                disk: 0,
                user: 0,
                ran: Vec::new(),
                exited: false,
                program_mem: vec![0u8; 65536],
            }
        }
        pub fn out_str(&self) -> String {
            String::from_utf8_lossy(&self.output).into_owned()
        }
        pub fn put(&mut self, drive: u8, name: &str, data: Vec<u8>) {
            self.drives[drive as usize].insert(name.to_string(), data);
        }
        pub fn has(&self, drive: u8, name: &str) -> bool {
            self.drives[drive as usize].contains_key(name)
        }
        pub fn get(&self, drive: u8, name: &str) -> Option<&Vec<u8>> {
            self.drives[drive as usize].get(name)
        }
        fn resolve(&self, drive: Option<u8>) -> u8 {
            drive.unwrap_or(self.disk)
        }
        fn match_pattern(&self, drive: u8, pattern: &str) -> Vec<String> {
            let (pname, pext) = match pattern.split_once('.') {
                Some((n, e)) => (n, e),
                None => (pattern, ""),
            };
            let mut out = Vec::new();
            for name in self.drives[drive as usize].keys() {
                let (fname, fext) = match name.split_once('.') {
                    Some((n, e)) => (n, e),
                    None => (name.as_str(), ""),
                };
                let match_part = |pat: &str, val: &str| -> bool {
                    // CP/M names are space-padded to the field width.
                    let mut padded = val.to_string();
                    while padded.len() < pat.len() {
                        padded.push(' ');
                    }
                    if padded.len() != pat.len() {
                        return false;
                    }
                    pat.chars()
                        .zip(padded.chars())
                        .all(|(p, v)| p == '?' || p.to_ascii_uppercase() == v.to_ascii_uppercase())
                };
                if match_part(pname, fname) && match_part(pext, fext) {
                    out.push(name.clone());
                }
            }
            out.sort();
            out
        }
    }

    impl System for FakeSystem {
        fn print_str(&mut self, s: &str) {
            self.output.extend_from_slice(s.as_bytes());
        }
        fn print_char(&mut self, ch: u8) {
            self.output.push(ch);
        }
        fn read_line(&mut self, buf: &mut [u8]) -> usize {
            if self.input_lines.is_empty() {
                return 0;
            }
            let line = self.input_lines.remove(0);
            let n = line.len().min(buf.len());
            buf[..n].copy_from_slice(&line.as_bytes()[..n]);
            n
        }
        fn dir(&mut self, drive: Option<u8>, pattern: Option<&str>) -> Vec<String> {
            let drive = self.resolve(drive);
            if !self.present[drive as usize] {
                return Vec::new();
            }
            match pattern {
                Some(p) => self.match_pattern(drive, p),
                None => {
                    let mut names: Vec<String> =
                        self.drives[drive as usize].keys().cloned().collect();
                    names.sort();
                    names
                }
            }
        }
        fn delete(&mut self, drive: Option<u8>, pattern: &str) -> usize {
            let drive = self.resolve(drive);
            let names = self.match_pattern(drive, pattern);
            let n = names.len();
            for name in names {
                self.drives[drive as usize].remove(&name);
            }
            n
        }
        fn rename(&mut self, drive: Option<u8>, old: &str, new: &str) -> Result<(), ()> {
            let drive = self.resolve(drive);
            let old_up = old.to_ascii_uppercase();
            let key = self.drives[drive as usize]
                .keys()
                .find(|k| k.to_ascii_uppercase() == old_up)
                .cloned();
            match key {
                Some(k) => {
                    let data = self.drives[drive as usize].remove(&k).unwrap();
                    self.drives[drive as usize].insert(new.to_ascii_uppercase(), data);
                    Ok(())
                }
                None => Err(()),
            }
        }
        fn read_file(&mut self, drive: Option<u8>, name: &str) -> Option<Vec<u8>> {
            let drive = self.resolve(drive);
            let up = name.to_ascii_uppercase();
            self.drives[drive as usize]
                .iter()
                .find(|(k, _)| k.to_ascii_uppercase() == up)
                .map(|(_, v)| v.clone())
        }
        fn write_file(&mut self, drive: Option<u8>, name: &str, data: &[u8]) -> Result<(), ()> {
            let drive = self.resolve(drive);
            if !self.present[drive as usize] {
                return Err(());
            }
            self.drives[drive as usize].insert(name.to_ascii_uppercase(), data.to_vec());
            Ok(())
        }
        fn current_disk(&self) -> u8 {
            self.disk
        }
        fn set_disk(&mut self, disk: u8) -> bool {
            if (disk as usize) < 26 && self.present[disk as usize] {
                self.disk = disk;
                true
            } else {
                false
            }
        }
        fn drive_line(&mut self, drive: u8) -> Option<String> {
            if self.present[drive as usize] {
                Some(alloc::format!("fake drive {}", (b'A' + drive) as char))
            } else {
                None
            }
        }
        fn user(&self) -> u8 {
            self.user
        }
        fn set_user(&mut self, user: u8) {
            self.user = user;
        }
        fn run_program(
            &mut self,
            drive: Option<u8>,
            name: &str,
            args: &str,
        ) -> Result<(), ProgramError> {
            let drive = self.resolve(drive);
            let up = name.to_ascii_uppercase();
            if self.drives[drive as usize].contains_key(&up) {
                self.ran.push((up, args.to_string()));
                Ok(())
            } else {
                Err(ProgramError::NotFound)
            }
        }
        fn save_memory(&mut self, pages: u8, drive: Option<u8>, name: &str) -> Result<(), ()> {
            let drive = self.resolve(drive);
            let n = pages as usize * 256;
            let data = self.program_mem[..n].to_vec();
            self.drives[drive as usize].insert(name.to_ascii_uppercase(), data);
            Ok(())
        }
        fn exit(&mut self) {
            self.exited = true;
        }
    }

    fn ccp() -> Ccp<FakeSystem> {
        let mut sys = FakeSystem::new();
        sys.put(0, "HELLO.TXT", b"Hello from drive A!\r\n".to_vec());
        sys.put(0, "README.TXT", b"Read me.\r\n".to_vec());
        sys.put(0, "HELLO", vec![0x90; 16]);
        sys.put(1, "BONLY.TXT", b"Only on drive B.\r\n".to_vec());
        Ccp::new(sys)
    }

    #[test]
    fn dir_lists_all_files() {
        let mut c = ccp();
        c.execute("DIR");
        let out = c.sys.out_str();
        assert!(out.contains("HELLO.TXT"), "out={}", out);
        assert!(out.contains("README.TXT"), "out={}", out);
        assert!(out.contains("HELLO"), "out={}", out);
    }

    #[test]
    fn dir_with_pattern() {
        let mut c = ccp();
        c.execute("DIR *.TXT");
        let out = c.sys.out_str();
        assert!(out.contains("HELLO.TXT"), "out={}", out);
        assert!(out.contains("README.TXT"), "out={}", out);
        assert!(!out.contains("HELLO  "), "out={}", out); // bare HELLO not listed
    }

    #[test]
    fn type_prints_file() {
        let mut c = ccp();
        c.execute("TYPE HELLO.TXT");
        assert!(c.sys.out_str().contains("Hello from drive A!"));
    }

    #[test]
    fn type_missing_file() {
        let mut c = ccp();
        c.execute("TYPE NOPE.TXT");
        assert!(c.sys.out_str().contains("File not found"));
    }

    #[test]
    fn era_deletes() {
        let mut c = ccp();
        c.execute("ERA README.TXT");
        assert!(!c.sys.has(0, "README.TXT"));
        assert!(c.sys.has(0, "HELLO.TXT"));
    }

    #[test]
    fn ren_renames() {
        let mut c = ccp();
        c.execute("REN NEW.TXT=HELLO.TXT");
        assert!(!c.sys.has(0, "HELLO.TXT"));
        assert!(c.sys.has(0, "NEW.TXT"));
    }

    #[test]
    fn ren_missing_reports() {
        let mut c = ccp();
        c.execute("REN NEW.TXT=NOPE.TXT");
        assert!(c.sys.out_str().contains("File not found"));
    }

    #[test]
    fn drive_switch() {
        let mut c = ccp();
        c.execute("B:");
        assert_eq!(c.sys.disk, 1);
        c.execute("A:");
        assert_eq!(c.sys.disk, 0);
    }

    #[test]
    fn drive_switch_to_absent_drive_fails() {
        let mut c = ccp();
        c.execute("Z:");
        assert_eq!(c.sys.disk, 0); // unchanged
        assert!(c.sys.out_str().contains("No drive Z:"), "out={}", c.sys.out_str());
    }

    #[test]
    fn drive_switch_changes_file_view() {
        let mut c = ccp();
        c.execute("B:");
        c.execute("DIR");
        let out = c.sys.out_str();
        assert!(out.contains("BONLY.TXT"), "out={}", out);
        assert!(!out.contains("HELLO.TXT"), "out={}", out);
    }

    #[test]
    fn dir_with_drive_prefix_keeps_current() {
        let mut c = ccp();
        c.execute("DIR B:");
        let out = c.sys.out_str();
        assert!(out.contains("BONLY.TXT"), "out={}", out);
        assert_eq!(c.sys.disk, 0);
    }

    #[test]
    fn type_with_drive_prefix() {
        let mut c = ccp();
        c.execute("TYPE B:BONLY.TXT");
        assert!(c.sys.out_str().contains("Only on drive B."));
        assert_eq!(c.sys.disk, 0);
    }

    #[test]
    fn drives_command_lists_installed_drives() {
        let mut c = ccp();
        c.execute("DRIVES");
        let out = c.sys.out_str();
        assert!(out.contains("A: fake drive A (current)"), "out={}", out);
        assert!(out.contains("B: fake drive B"), "out={}", out);
        assert!(!out.contains("Z:"), "out={}", out);
    }

    #[test]
    fn runs_program_from_drive_prefix() {
        let mut c = ccp();
        c.sys.put(1, "BPROG", vec![0x90; 8]);
        c.execute("B:BPROG");
        assert_eq!(c.sys.ran.len(), 1);
        assert_eq!(c.sys.ran[0].0, "BPROG");
        assert_eq!(c.sys.disk, 0); // current drive unchanged
    }

    #[test]
    fn save_with_drive_prefix() {
        let mut c = ccp();
        c.execute("SAVE 1 B:OUT.BIN");
        assert!(c.sys.has(1, "OUT.BIN"));
        assert!(!c.sys.has(0, "OUT.BIN"));
    }

    #[test]
    fn user_command() {
        let mut c = ccp();
        c.execute("USER 3");
        assert_eq!(c.sys.user, 3);
        c.execute("USER 99");
        assert_eq!(c.sys.user, 3); // unchanged (out of range)
    }

    #[test]
    fn unknown_command_prints_question() {
        let mut c = ccp();
        c.execute("FROBNICATE");
        assert!(c.sys.out_str().contains("?FROBNICATE"), "out={}", c.sys.out_str());
    }

    #[test]
    fn runs_program_by_bare_name() {
        let mut c = ccp();
        c.execute("HELLO");
        assert_eq!(c.sys.ran.len(), 1);
        assert_eq!(c.sys.ran[0].0, "HELLO");
    }

    #[test]
    fn runs_program_with_args() {
        let mut c = ccp();
        c.execute("HELLO foo bar");
        assert_eq!(c.sys.ran.len(), 1);
        assert_eq!(c.sys.ran[0].1, "foo bar");
    }

    #[test]
    fn runs_dot_bin_fallback() {
        let mut c = ccp();
        c.sys.drives[0].remove("HELLO");
        c.sys.put(0, "PROG.BIN", vec![0x90; 8]);
        c.execute("PROG");
        assert_eq!(c.sys.ran.len(), 1);
        assert_eq!(c.sys.ran[0].0, "PROG.BIN");
    }

    #[test]
    fn save_writes_pages() {
        let mut c = ccp();
        for i in 0..512 {
            c.sys.program_mem[i] = (i % 256) as u8;
        }
        c.execute("SAVE 2 OUT.BIN");
        let data = c.sys.get(0, "OUT.BIN").unwrap();
        assert_eq!(data.len(), 512);
        assert_eq!(data[0], 0);
        assert_eq!(data[511], 255);
    }

    #[test]
    fn bye_exits() {
        let mut c = ccp();
        let action = c.execute("BYE");
        assert_eq!(action, CcpAction::Exit);
    }

    #[test]
    fn empty_line_is_noop() {
        let mut c = ccp();
        let action = c.execute("   ");
        assert_eq!(action, CcpAction::Continue);
        assert!(c.sys.output.is_empty());
    }
}
