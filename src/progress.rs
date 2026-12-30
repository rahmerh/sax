use std::io::{self, IsTerminal, Read};

use indicatif::{ProgressBar, ProgressStyle};

use crate::util::terminal::escape_control_chars;

pub trait ProgressReporter {
    fn start(&mut self, action: &'static str, total: Option<u64>);
    fn set_message(&mut self, message: String);
    fn inc(&mut self, bytes: u64);
    fn finish(&mut self);
}

#[derive(Default)]
pub struct NoProgress;

impl ProgressReporter for NoProgress {
    fn start(&mut self, _action: &'static str, _total: Option<u64>) {}
    fn set_message(&mut self, _message: String) {}
    fn inc(&mut self, _bytes: u64) {}
    fn finish(&mut self) {}
}

pub struct TerminalProgress {
    bar: Option<ProgressBar>,
}

impl TerminalProgress {
    pub fn stderr() -> Box<dyn ProgressReporter> {
        if io::stderr().is_terminal() {
            Box::new(Self { bar: None })
        } else {
            Box::<NoProgress>::default()
        }
    }
}

impl ProgressReporter for TerminalProgress {
    fn start(&mut self, action: &'static str, total: Option<u64>) {
        let bar = match total {
            Some(total) => {
                let bar = ProgressBar::new(total);
                bar.set_style(
                    ProgressStyle::with_template(
                        "{prefix:.cyan} [{bar:30.cyan/blue}] {bytes}/{total_bytes} {elapsed} {wide_msg}",
                    )
                    .unwrap()
                    .progress_chars("=> "),
                );
                bar
            }
            None => {
                let bar = ProgressBar::new_spinner();
                bar.enable_steady_tick(std::time::Duration::from_millis(120));
                bar.set_style(
                    ProgressStyle::with_template(
                        "{spinner:.cyan} {prefix:.cyan} {bytes} {elapsed} {wide_msg}",
                    )
                    .unwrap(),
                );
                bar
            }
        };

        bar.set_prefix(action);
        self.bar = Some(bar);
    }

    fn set_message(&mut self, message: String) {
        if let Some(bar) = &self.bar {
            bar.set_message(escape_control_chars(&message));
        }
    }

    fn inc(&mut self, bytes: u64) {
        if let Some(bar) = &self.bar {
            bar.inc(bytes);
        }
    }

    fn finish(&mut self) {
        if let Some(bar) = self.bar.take() {
            bar.finish_and_clear();
        }
    }
}

/// Wraps a reader and reports every byte read to a progress reporter.
pub struct ProgressRead<'a, R> {
    inner: R,
    progress: &'a mut dyn ProgressReporter,
}

impl<'a, R> ProgressRead<'a, R> {
    pub fn new(inner: R, progress: &'a mut dyn ProgressReporter) -> Self {
        Self { inner, progress }
    }
}

impl<R: Read> Read for ProgressRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = self.inner.read(buf)?;

        if bytes > 0 {
            self.progress.inc(bytes as u64);
        }

        Ok(bytes)
    }
}

#[cfg(test)]
#[derive(Default)]
pub struct RecordingProgress {
    pub started: Option<(&'static str, Option<u64>)>,
    pub bytes: u64,
    pub finished: bool,
}

#[cfg(test)]
impl ProgressReporter for RecordingProgress {
    fn start(&mut self, action: &'static str, total: Option<u64>) {
        self.started = Some((action, total));
    }

    fn set_message(&mut self, _message: String) {}

    fn inc(&mut self, bytes: u64) {
        self.bytes += bytes;
    }

    fn finish(&mut self) {
        self.finished = true;
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use kernal::prelude::*;

    use super::*;

    #[test]
    fn progress_read_should_report_every_byte_read() {
        // Arrange
        let mut progress = RecordingProgress::default();
        let mut reader = ProgressRead::new(Cursor::new("0123456789"), &mut progress);
        let mut out = Vec::new();

        // Act
        io::copy(&mut reader, &mut out).unwrap();

        // Assert
        assert_that!(out).is_equal_to(b"0123456789".to_vec());
        assert_that!(progress.bytes).is_equal_to(10);
    }

    #[test]
    fn terminal_progress_should_escape_control_characters_in_the_message() {
        // Arrange
        let bar = ProgressBar::hidden();
        let mut progress = TerminalProgress {
            bar: Some(bar.clone()),
        };

        // Act
        progress.set_message("evil\x1b[2J.txt".to_string());

        // Assert
        assert_that!(bar.message().as_str()).is_equal_to(r"evil\x1b[2J.txt");
    }
}
