//! Unified append-only diagnostic log and panic hook writing to `logs/spotifine.log`.
//! Routes both shell diagnostics and the in-process `log` facade (librespot, symphonia,
//! renderer-engine) into one timestamped UTC file, filtering sensitive token targets.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);
static LOG_TX: OnceLock<SyncSender<LogCommand>> = OnceLock::new();
static LOGGER_INSTALLED: Once = Once::new();
static PANIC_HOOK_INSTALLED: Once = Once::new();

const APP_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
const LOG_QUEUE_CAPACITY: usize = 1024;

enum LogCommand {
    SetPath(PathBuf),
    Line { line: String, urgent: bool },
    Flush,
}

struct SpotifineLogger;

impl ::log::Log for SpotifineLogger {
    fn enabled(&self, metadata: &::log::Metadata<'_>) -> bool {
        let target = metadata.target();
        let max = if target.starts_with("librespot_core::login5")
            || target.starts_with("librespot_core::token")
            || target.starts_with("librespot_core::spclient")
        {
            // Upstream token providers print credentials at trace/debug level.
            ::log::LevelFilter::Warn
        } else if target.starts_with("symphonia_") {
            ::log::LevelFilter::Error
        } else {
            ::log::LevelFilter::Info
        };
        metadata.level() <= max
    }

    fn log(&self, record: &::log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            ::log::Level::Error => "ERROR",
            ::log::Level::Warn => "WARN",
            ::log::Level::Info => "INFO",
            ::log::Level::Debug => "DEBUG",
            ::log::Level::Trace => "TRACE",
        };
        append(level, &format!("[{}] {}", record.target(), record.args()));
    }

    fn flush(&self) {
        if let Some(tx) = LOG_TX.get() {
            let _ = tx.try_send(LogCommand::Flush);
        }
    }
}

static APP_LOGGER: SpotifineLogger = SpotifineLogger;

/// Opens `logs/spotifine.log`, rolls an oversized previous file aside, installs
/// the unified `log` facade, and registers the process panic hook.
pub fn init(logs_dir: PathBuf) {
    let _ = std::fs::create_dir_all(&logs_dir);
    let path = logs_dir.join("spotifine.log");
    let mut log_file = LOG_FILE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((bytes, previous)) = rotate_file(&path, APP_LOG_MAX_BYTES) {
        append_to(
            &path,
            "INFO",
            &format!("log rolled at {bytes} bytes -> {}", previous.display()),
        );
    }
    *log_file = Some(path.clone());
    drop(log_file);

    let tx = LOG_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<LogCommand>(LOG_QUEUE_CAPACITY);
        let _ = std::thread::Builder::new()
            .name("spotifine-log".to_owned())
            .spawn(move || run_log_writer(rx));
        tx
    });
    let _ = tx.send(LogCommand::SetPath(path));

    LOGGER_INSTALLED.call_once(|| {
        if ::log::set_logger(&APP_LOGGER).is_ok() {
            ::log::set_max_level(::log::LevelFilter::Info);
        }
    });
    PANIC_HOOK_INSTALLED.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let thread = std::thread::current()
                .name()
                .unwrap_or("<unnamed>")
                .to_owned();
            let report = format_panic_report(&thread, info);
            eprintln!("{report}");
            if let Ok(guard) = LOG_FILE.lock() {
                if let Some(path) = guard.as_ref() {
                    append_to(path, "PANIC", &report);
                }
            }
        }));
    });
}

pub fn info(message: &str) {
    append("INFO", message);
}

pub fn warn(message: &str) {
    append("WARN", message);
}

pub fn error(message: &str) {
    append("ERROR", message);
}

fn format_panic_report(thread: &str, info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = if let Some(message) = info.payload().downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = info.payload().downcast_ref::<String>() {
        message.clone()
    } else {
        "Box<dyn Any>".to_owned()
    };
    let location = info
        .location()
        .map(|location| format!("{location}"))
        .unwrap_or_else(|| "unknown location".to_owned());
    let backtrace = std::backtrace::Backtrace::capture();
    format!("thread '{thread}' panicked at {location}:\n{payload}\nstack backtrace:\n{backtrace}")
}

fn rotate_file(path: &Path, max_bytes: u64) -> Option<(u64, PathBuf)> {
    let metadata = std::fs::metadata(path).ok()?;
    if metadata.len() < max_bytes {
        return None;
    }
    let previous = path.with_extension("log.1");
    let _ = std::fs::remove_file(&previous);
    std::fs::rename(path, &previous).ok()?;
    Some((metadata.len(), previous))
}

fn run_log_writer(rx: Receiver<LogCommand>) {
    let mut writer: Option<BufWriter<File>> = None;
    let mut current_path: Option<PathBuf> = None;

    let open_writer = |path: &Path| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
            .map(BufWriter::new)
    };

    let apply = |cmd: LogCommand,
                 writer: &mut Option<BufWriter<File>>,
                 current_path: &mut Option<PathBuf>,
                 needs_flush: &mut bool| {
        match cmd {
            LogCommand::SetPath(path) => {
                if let Some(file) = writer.as_mut() {
                    let _ = file.flush();
                }
                *writer = open_writer(&path);
                *current_path = Some(path);
                *needs_flush = false;
            }
            LogCommand::Line { line, urgent } => {
                if writer.is_none() {
                    if let Some(path) = current_path.as_deref() {
                        *writer = open_writer(path);
                    }
                }
                if let Some(file) = writer.as_mut() {
                    let _ = file.write_all(line.as_bytes());
                    if urgent {
                        let _ = file.flush();
                        *needs_flush = false;
                    } else {
                        *needs_flush = true;
                    }
                }
            }
            LogCommand::Flush => {
                if let Some(file) = writer.as_mut() {
                    let _ = file.flush();
                }
                *needs_flush = false;
            }
        }
    };

    while let Ok(cmd) = rx.recv() {
        let mut needs_flush = false;
        apply(cmd, &mut writer, &mut current_path, &mut needs_flush);
        while let Ok(next) = rx.try_recv() {
            apply(next, &mut writer, &mut current_path, &mut needs_flush);
        }
        if needs_flush {
            if let Some(file) = writer.as_mut() {
                let _ = file.flush();
            }
        }
    }
    if let Some(file) = writer.as_mut() {
        let _ = file.flush();
    }
}

fn append(level: &str, message: &str) {
    let Some(tx) = LOG_TX.get() else {
        return;
    };
    let line = format!("[{}] {level} {message}\n", format_timestamp());
    let urgent = matches!(level, "WARN" | "ERROR" | "PANIC");
    let _ = tx.try_send(LogCommand::Line { line, urgent });
}

fn append_to(path: &Path, level: &str, message: &str) {
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let _ = writeln!(file, "[{}] {level} {message}", format_timestamp());
    let _ = file.flush();
}

/// `YYYY-MM-DD HH:MM:SS.mmm` UTC for now.
pub fn format_timestamp() -> String {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format_timestamp_utc(duration.as_secs(), duration.subsec_millis())
}

fn format_timestamp_utc(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let seconds_of_day = secs % 86_400;
    let hours = seconds_of_day / 3_600;
    let minutes = (seconds_of_day % 3_600) / 60;
    let seconds = seconds_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use ::log::Log as _;

    use super::*;

    #[test]
    fn timestamp_renders_civil_utc_time() {
        assert_eq!(format_timestamp_utc(0, 0), "1970-01-01 00:00:00.000");
        assert_eq!(format_timestamp_utc(86_400, 5), "1970-01-02 00:00:00.005");
        assert_eq!(format_timestamp_utc(951_782_400, 0), "2000-02-29 00:00:00.000");
        assert_eq!(format_timestamp_utc(1_720_000_000, 999), "2024-07-03 09:46:40.999");
        assert_eq!(format_timestamp_utc(1_719_964_800 + 86_399, 1), "2024-07-03 23:59:59.001");
    }

    #[test]
    fn logger_filters_sensitive_targets_and_symphonia_noise() {
        let meta = |target, level| ::log::Metadata::builder().target(target).level(level).build();
        assert!(!APP_LOGGER.enabled(&meta("librespot_core::token", ::log::Level::Info)));
        assert!(!APP_LOGGER.enabled(&meta("librespot_core::login5", ::log::Level::Info)));
        assert!(!APP_LOGGER.enabled(&meta("librespot_core::spclient", ::log::Level::Info)));
        assert!(APP_LOGGER.enabled(&meta("librespot_core::token", ::log::Level::Warn)));
        assert!(!APP_LOGGER.enabled(&meta("symphonia_format_ogg", ::log::Level::Warn)));
        assert!(APP_LOGGER.enabled(&meta("symphonia_format_ogg", ::log::Level::Error)));
        assert!(APP_LOGGER.enabled(&meta("renderer_engine", ::log::Level::Info)));
    }

    #[test]
    fn append_and_rotation_preserve_previous_generation() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-log-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spotifine.log");
        let rolled = path.with_extension("log.1");
        std::fs::write(&rolled, b"obsolete").unwrap();
        std::fs::write(&path, vec![b'a'; 31]).unwrap();
        assert!(rotate_file(&path, 32).is_none());

        std::fs::write(&path, vec![b'b'; 32]).unwrap();
        assert!(rotate_file(&path, 32).is_some());
        assert!(!path.exists());
        assert_eq!(std::fs::read(&rolled).unwrap(), vec![b'b'; 32]);
        append_to(&path, "INFO", "new diagnostics");
        let current = std::fs::read_to_string(&path).unwrap();
        assert!(current.starts_with('[') && current.contains("INFO new diagnostics"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn buffered_writer_persists_batched_lines_on_drain() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-log-buf-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spotifine.log");
        let (tx, rx) = mpsc::sync_channel::<LogCommand>(LOG_QUEUE_CAPACITY);
        let handle = std::thread::spawn(move || run_log_writer(rx));
        tx.send(LogCommand::SetPath(path.clone())).unwrap();
        tx.try_send(LogCommand::Line {
            line: "[2026-01-01 00:00:00.000] INFO first\n".to_owned(),
            urgent: false,
        })
        .unwrap();
        tx.try_send(LogCommand::Line {
            line: "[2026-01-01 00:00:00.001] WARN second\n".to_owned(),
            urgent: true,
        })
        .unwrap();
        drop(tx);
        handle.join().unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("INFO first\n"));
        assert!(content.contains("WARN second\n"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
