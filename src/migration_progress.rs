// SPDX-License-Identifier: GPL-2.0-only

use std::{
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

pub(crate) fn stage(label: &str) {
    let _ = writeln!(io::stderr().lock(), "{label}");
}

pub(crate) struct Progress<'a> {
    label: &'a str,
    unit: &'a str,
    total: u64,
    done: u64,
    terminal: bool,
    last: Instant,
    open: bool,
}

impl<'a> Progress<'a> {
    pub(crate) fn new(label: &'a str, total: u64, unit: &'a str) -> Self {
        let mut progress = Self {
            label, unit, total, done: 0,
            terminal: io::stderr().is_terminal(),
            last: Instant::now(), open: true,
        };
        progress.render(false);
        progress
    }

    pub(crate) fn advance(&mut self, amount: u64) {
        self.done += amount;
        let interval = if self.terminal { Duration::from_millis(250) } else { Duration::from_secs(15) };
        if self.last.elapsed() >= interval {
            self.render(false);
        }
    }

    pub(crate) fn finish(mut self) {
        self.render(true);
        self.open = false;
    }

    fn render(&mut self, final_line: bool) {
        let fraction = if self.total == 0 {
            f64::from(u8::from(final_line))
        } else {
            (self.done as f64 / self.total as f64).min(1.0)
        };
        let mut output = io::stderr().lock();
        if self.terminal {
            const WIDTH: usize = 16;
            let filled = (fraction * WIDTH as f64) as usize;
            let _ = write!(output, "\r\x1b[2K{} [{}{}] {:5.1}% {}/{} {}",
                self.label, "#".repeat(filled), "-".repeat(WIDTH - filled), fraction * 100.0,
                self.done, self.total, self.unit);
            if final_line {
                let _ = writeln!(output);
            }
            let _ = output.flush();
        } else {
            let _ = writeln!(output, "{}: {:.1}% {}/{} {}", self.label, fraction * 100.0,
                self.done, self.total, self.unit);
        }
        self.last = Instant::now();
    }
}

impl Drop for Progress<'_> {
    fn drop(&mut self) {
        if self.terminal && self.open {
            let _ = writeln!(io::stderr().lock());
        }
    }
}
