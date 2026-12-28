mod spinner {
    use std::io::{self, Write};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    #[derive(Clone, Debug)]
    pub struct ProgressDrawTarget;

    impl ProgressDrawTarget {
        pub fn stderr() -> Self {
            Self
        }
    }

    #[derive(Clone, Debug)]
    pub struct ProgressStyle {
        spinner: Vec<&'static str>,
    }

    #[derive(Clone, Debug)]
    pub struct TemplateError;

    impl ProgressStyle {
        pub fn with_template(_template: &str) -> Result<Self, TemplateError> {
            Ok(Self::default_spinner())
        }

        pub fn default_spinner() -> Self {
            Self {
                spinner: vec!["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
            }
        }
    }

    #[derive(Debug)]
    struct SpinnerState {
        running: AtomicBool,
        message: Mutex<String>,
        style: Mutex<ProgressStyle>,
    }

    #[derive(Debug)]
    pub struct ProgressBar {
        state: Arc<SpinnerState>,
        handle: Mutex<Option<JoinHandle<()>>>,
    }

    impl ProgressBar {
        pub fn new_spinner() -> Self {
            Self {
                state: Arc::new(SpinnerState {
                    running: AtomicBool::new(false),
                    message: Mutex::new(String::new()),
                    style: Mutex::new(ProgressStyle::default_spinner()),
                }),
                handle: Mutex::new(None),
            }
        }

        pub fn set_draw_target(&self, _target: ProgressDrawTarget) {}

        pub fn enable_steady_tick(&self, interval: Duration) {
            let mut handle = self.handle.lock().expect("spinner handle lock");
            if handle.is_some() {
                return;
            }
            self.state.running.store(true, Ordering::SeqCst);
            let state = Arc::clone(&self.state);
            let thread_handle = thread::spawn(move || {
                let mut idx = 0usize;
                while state.running.load(Ordering::SeqCst) {
                    let message = {
                        let guard = state.message.lock().expect("spinner message lock");
                        guard.clone()
                    };
                    let frames = {
                        let guard = state.style.lock().expect("spinner style lock");
                        guard.spinner.clone()
                    };
                    if !frames.is_empty() {
                        let frame = frames[idx % frames.len()];
                        idx = idx.wrapping_add(1);
                        let _ = write_line(&format!("{frame} {message}"));
                    }
                    thread::sleep(interval);
                }
            });
            *handle = Some(thread_handle);
        }

        pub fn set_style(&self, style: ProgressStyle) {
            let mut guard = self.state.style.lock().expect("spinner style lock");
            *guard = style;
        }

        pub fn set_message<S: Into<String>>(&self, message: S) {
            let mut guard = self.state.message.lock().expect("spinner message lock");
            *guard = message.into();
        }

        pub fn finish_with_message<S: Into<String>>(&self, message: S) {
            self.state.running.store(false, Ordering::SeqCst);
            if let Some(handle) = self.handle.lock().expect("spinner handle lock").take() {
                let _ = handle.join();
            }
            let message = message.into();
            let _ = write_line(&message);
            let _ = writeln!(io::stderr());
        }
    }

    impl Drop for ProgressBar {
        fn drop(&mut self) {
            self.state.running.store(false, Ordering::SeqCst);
            if let Some(handle) = self.handle.lock().expect("spinner handle lock").take() {
                let _ = handle.join();
            }
        }
    }

    fn write_line(text: &str) -> io::Result<()> {
        let mut err = io::stderr().lock();
        write!(err, "\r\x1b[2K{}", text)?;
        err.flush()
    }
}

use spinner::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub enum UiMode {
    Auto,
    Plain,
    Pretty,
}

#[derive(Clone, Debug)]
pub struct Ui {
    mode: UiMode,
    is_tty: bool,
    disable_pretty: bool,
}

impl Ui {
    pub fn new(mode: UiMode, is_tty: bool, disable_pretty: bool) -> Self {
        Self {
            mode,
            is_tty,
            disable_pretty,
        }
    }

    pub fn from_args(ui_flag: Option<&str>, is_tty: bool, disable_pretty: bool) -> Self {
        let mode = match ui_flag {
            Some("plain") => UiMode::Plain,
            Some("pretty") => UiMode::Pretty,
            _ => UiMode::Auto,
        };
        Self::new(mode, is_tty, disable_pretty)
    }

    /// Opens a stage: one named step of a command, with a line on stderr
    /// when it starts and one when it closes.
    ///
    /// The closing line says how the stage went, so the caller has to say:
    /// [`StageGuard::end`] with the step's `Result`, [`StageGuard::done`] for
    /// a step that cannot fail, [`StageGuard::finish`] where the verdict is a
    /// value (a verify report that came back, and says the chain is broken).
    /// A stage that is left without any of them, by a `?` or a panic, closes
    /// as failed. Before this the closing line was a check mark whatever
    /// happened, so a failed verification read `✔ Verify sealed log` one line
    /// above its own `Error:`.
    ///
    /// Bind the guard to a name that is used (`let stage = …`), never to
    /// `_stage`: the compiler says nothing about an underscore name that is
    /// never ended, and it would close as failed on every run that worked.
    /// `tests/cli_first_run.rs` holds the whole tree to that.
    pub fn stage(&self, name: &str) -> StageGuard {
        let use_pretty = self.is_tty
            && match self.mode {
                UiMode::Pretty => true,
                UiMode::Auto => !self.disable_pretty,
                UiMode::Plain => false,
            };

        if use_pretty {
            let spinner = ProgressBar::new_spinner();
            spinner.set_draw_target(ProgressDrawTarget::stderr());
            spinner.enable_steady_tick(Duration::from_millis(120));
            let style = ProgressStyle::with_template("{spinner} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner());
            spinner.set_style(style);
            spinner.set_message(format!("{name}…"));
            StageGuard::new(name.to_string(), Some(spinner))
        } else {
            eprintln!("==> {}", name);
            StageGuard::new(name.to_string(), None)
        }
    }
}

/// One open stage. See [`Ui::stage`] for how it is closed.
#[must_use = "a stage closes as failed unless it is ended: call .end(result), .done() or .finish(ok)"]
pub struct StageGuard {
    name: String,
    start: Instant,
    spinner: Option<ProgressBar>,
    /// Whether the stage did what its name says. False until the caller says
    /// otherwise, so every way out that is not a stated success closes as
    /// failed.
    succeeded: bool,
}

impl StageGuard {
    fn new(name: String, spinner: Option<ProgressBar>) -> Self {
        Self {
            name,
            start: Instant::now(),
            spinner,
            succeeded: false,
        }
    }

    /// Closes the stage as `result` went, and hands `result` back.
    ///
    /// `ui.stage("Open kernel").end(Kernel::open(&cfg))?` opens the stage,
    /// then runs the step (a receiver is evaluated before its arguments),
    /// then closes it.
    #[allow(dead_code)] // this file is compiled into seven programs; each uses the closers it needs
    pub fn end<T, E>(self, result: Result<T, E>) -> Result<T, E> {
        self.finish(result.is_ok());
        result
    }

    /// Closes the stage as done: it did what its name says.
    #[allow(dead_code)] // this file is compiled into seven programs; each uses the closers it needs
    pub fn done(self) {
        self.finish(true);
    }

    /// Closes the stage as `succeeded` says. For a step whose verdict is a
    /// value and not an `Err`, and for a failure the command survives (a
    /// camera that is down at boot).
    #[allow(dead_code)] // this file is compiled into seven programs; each uses the closers it needs
    pub fn finish(mut self, succeeded: bool) {
        self.succeeded = succeeded;
    }
}

impl Drop for StageGuard {
    fn drop(&mut self) {
        let message = closing_line(&self.name, self.start.elapsed(), self.succeeded);
        if let Some(spinner) = &self.spinner {
            spinner.finish_with_message(message);
        } else {
            eprintln!("{message}");
        }
    }
}

/// A stage's closing line. The failed form carries the word as well as the
/// mark: the two marks are one byte apart in UTF-8, and a transcript read in
/// the wrong encoding shows them as near-identical noise.
fn closing_line(name: &str, elapsed: Duration, succeeded: bool) -> String {
    let elapsed = format_duration(elapsed);
    if succeeded {
        format!("✔ {name} ({elapsed})")
    } else {
        format!("✖ {name} failed ({elapsed})")
    }
}

fn format_duration(duration: Duration) -> String {
    if duration.as_secs() >= 1 {
        format!("{:.2}s", duration.as_secs_f64())
    } else {
        format!("{}ms", duration.as_millis())
    }
}
