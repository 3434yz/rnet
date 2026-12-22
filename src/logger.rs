use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
    Fatal = 4,
}

impl Default for Level {
    fn default() -> Self {
        Level::Info
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
            Level::Fatal => "FATAL",
        };
        f.write_str(s)
    }
}

/// Custom logger trait compatible with gnet's pluggable logger design.
pub trait Logger: Send + Sync + 'static {
    fn log(&self, level: Level, args: fmt::Arguments<'_>);

    fn enabled(&self, _level: Level) -> bool {
        true
    }
}

/// Default logger that writes structured lines to stderr or an append-only log file.
pub struct DefaultLogger {
    level: Level,
    file: Option<Mutex<File>>,
}

impl DefaultLogger {
    pub fn new(level: Level, path: Option<&str>) -> io::Result<Self> {
        let file = match path {
            Some(p) if !p.is_empty() => {
                let f = OpenOptions::new().create(true).append(true).open(p)?;
                Some(Mutex::new(f))
            }
            _ => None,
        };
        Ok(Self { level, file })
    }

    pub fn stderr(level: Level) -> Self {
        Self { level, file: None }
    }
}

impl Logger for DefaultLogger {
    fn enabled(&self, level: Level) -> bool {
        level >= self.level
    }

    fn log(&self, level: Level, args: fmt::Arguments<'_>) {
        if !self.enabled(level) {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs();
        let millis = now.subsec_millis();
        let line = format!("[{}.{:03}] [{}] {}\n", secs, millis, level, args);

        if let Some(ref file_mutex) = self.file {
            if let Ok(mut f) = file_mutex.lock() {
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
                return;
            }
        }
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(line.as_bytes());
    }
}

/// Cloneable, Debug-friendly handle wrapping any [`Logger`].
#[derive(Clone)]
pub struct LoggerHandle {
    inner: Arc<dyn Logger>,
}

impl LoggerHandle {
    pub fn new<L: Logger>(logger: L) -> Self {
        Self {
            inner: Arc::new(logger),
        }
    }

    pub fn from_arc(inner: Arc<dyn Logger>) -> Self {
        Self { inner }
    }

    #[inline]
    pub fn log(&self, level: Level, args: fmt::Arguments<'_>) {
        if self.inner.enabled(level) {
            self.inner.log(level, args);
        }
    }

    #[inline]
    pub fn debug(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Debug, args);
    }

    #[inline]
    pub fn info(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Info, args);
    }

    #[inline]
    pub fn warn(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Warn, args);
    }

    #[inline]
    pub fn error(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Error, args);
    }

    #[inline]
    pub fn fatal(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Fatal, args);
    }
}

impl fmt::Debug for LoggerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LoggerHandle(..)")
    }
}

impl Default for LoggerHandle {
    fn default() -> Self {
        Self::new(DefaultLogger::stderr(Level::Info))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingLogger {
        min_level: Level,
        count: Arc<AtomicUsize>,
    }

    impl Logger for CountingLogger {
        fn enabled(&self, level: Level) -> bool {
            level >= self.min_level
        }

        fn log(&self, _level: Level, _args: fmt::Arguments<'_>) {
            self.count.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn test_level_filtering() {
        let count = Arc::new(AtomicUsize::new(0));
        let logger = LoggerHandle::new(CountingLogger {
            min_level: Level::Warn,
            count: count.clone(),
        });

        logger.debug(format_args!("ignored"));
        logger.info(format_args!("ignored"));
        logger.warn(format_args!("counted"));
        logger.error(format_args!("counted"));
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_file_logger() {
        let path = std::env::temp_dir().join(format!(
            "rnet_logger_test_{}.log",
            std::process::id()
        ));
        let path_str = path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&path);

        let logger = LoggerHandle::new(DefaultLogger::new(Level::Info, Some(&path_str)).unwrap());
        logger.debug(format_args!("secret debug"));
        logger.info(format_args!("hello {}", 42));
        logger.error(format_args!("boom"));

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.contains("secret debug"));
        assert!(content.contains("[INFO] hello 42"));
        assert!(content.contains("[ERROR] boom"));

        let _ = std::fs::remove_file(&path);
    }
}
