//! Управление процессом сервера (§8): запуск, остановка, чтение вывода.
//!
//! Архитектура: процесс порождается через `std::process`, его stdout/stderr
//! читаются в фоновых потоках и отправляются в UI через `async-channel`,
//! который потребляется на главном контексте GLib (`glib::spawn_future_local`).

use crate::server::{LogLine, Server};
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

/// События от процесса сервера, доставляемые в UI.
#[derive(Debug, Clone)]
pub enum ServerEvent {
    Log(LogLine),
    /// Процесс завершился с указанным кодом (None — убит сигналом).
    Exited(Option<i32>),
}

/// Дескриптор запущенного процесса сервера.
pub struct ProcessHandle {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    control: mpsc::Sender<ProcessControl>,
    alive: Arc<AtomicBool>,
    pub pid: u32,
}

enum ProcessControl {
    Kill,
}

impl ProcessHandle {
    /// Отправить команду в stdin сервера (добавляет `\n`).
    pub fn send_command(&self, cmd: &str) -> std::io::Result<()> {
        let mut guard = self.stdin.lock().unwrap();
        if let Some(stdin) = guard.as_mut() {
            stdin.write_all(cmd.as_bytes())?;
            stdin.write_all(b"\n")?;
            stdin.flush()?;
            Ok(())
        } else {
            Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stdin закрыт"))
        }
    }

    /// Мягкая остановка: отправить `stop` (§8.2). Фактическое завершение
    /// отслеживается потоком ожидания, который пришлёт `ServerEvent::Exited`.
    pub fn stop_soft(&self) -> std::io::Result<()> {
        self.send_command("stop")
    }

    /// Жёсткое завершение процесса (SIGKILL).
    pub fn kill(&self) {
        let _ = self.control.send(ProcessControl::Kill);
    }

    /// Жив ли процесс по данным потока-supervisor.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

/// Убедиться, что eula.txt существует и принят (§8.1).
/// Возвращает true, если eula уже принята или была принята сейчас.
pub fn ensure_eula(server: &Server, accept: bool) -> std::io::Result<bool> {
    let path = server.eula_file();
    let accepted = std::fs::read_to_string(&path)
        .map(|s| s.lines().any(|l| l.trim().eq_ignore_ascii_case("eula=true")))
        .unwrap_or(false);
    if accepted {
        return Ok(true);
    }
    if accept {
        std::fs::write(&path, "eula=true\n")?;
        return Ok(true);
    }
    Ok(false)
}

/// Запустить сервер. Возвращает дескриптор процесса и приёмник событий.
pub fn spawn_server(
    server: &Server,
) -> anyhow::Result<(ProcessHandle, async_channel::Receiver<ServerEvent>)> {
    let mut command = Command::new(&server.java_path);
    command
        .args(&server.jvm_args)
        .arg("-jar")
        .arg(&server.jar_file)
        .arg("nogui")
        .current_dir(&server.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn()?;
    let pid = child.id();

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdin = child.stdin.take();

    let (tx, rx) = async_channel::unbounded::<ServerEvent>();

    // Чтение stdout построчно.
    if let Some(out) = stdout {
        let tx = tx.clone();
        thread::spawn(move || {
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                if tx.send_blocking(ServerEvent::Log(LogLine::new(line))).is_err() {
                    break;
                }
            }
        });
    }

    // Чтение stderr построчно.
    if let Some(err) = stderr {
        let tx = tx.clone();
        thread::spawn(move || {
            let reader = BufReader::new(err);
            for line in reader.lines().map_while(Result::ok) {
                if tx.send_blocking(ServerEvent::Log(LogLine::new(line))).is_err() {
                    break;
                }
            }
        });
    }

    // Supervisor единолично владеет Child. UI отправляет ему команды через канал,
    // поэтому главный поток не блокируется на wait() и не работает с сырым PID.
    let (control_tx, control_rx) = mpsc::channel();
    let alive = Arc::new(AtomicBool::new(true));
    let alive_wait = alive.clone();
    let tx_wait = tx.clone();
    thread::spawn(move || {
        let code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) => {}
                Err(_) => break None,
            }

            match control_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(ProcessControl::Kill) => {
                    let _ = child.kill();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = child.kill();
                    break child.wait().ok().and_then(|status| status.code());
                }
            }
        };
        alive_wait.store(false, Ordering::Release);
        let _ = tx_wait.send_blocking(ServerEvent::Exited(code));
    });

    let handle = ProcessHandle {
        stdin: Arc::new(Mutex::new(stdin)),
        control: control_tx,
        alive,
        pid,
    };

    Ok((handle, rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Instant;

    #[test]
    fn repeated_force_kill_does_not_block() {
        let mut server = Server::new(
            "test".into(),
            std::env::temp_dir(),
            PathBuf::from("unused.jar"),
        );
        server.java_path = PathBuf::from("/bin/sh");
        server.jvm_args = vec!["-c".into(), "sleep 30".into()];

        for _ in 0..3 {
            let (handle, rx) = spawn_server(&server).expect("test process must start");

            let started = Instant::now();
            handle.kill();
            assert!(
                started.elapsed() < Duration::from_millis(50),
                "kill must not wait for the process supervisor"
            );

            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match rx.try_recv() {
                    Ok(ServerEvent::Exited(_)) => break,
                    Ok(ServerEvent::Log(_)) | Err(async_channel::TryRecvError::Empty) => {}
                    Err(async_channel::TryRecvError::Closed) => {
                        panic!("event channel closed before Exited")
                    }
                }
                assert!(Instant::now() < deadline, "process did not exit after kill");
                thread::sleep(Duration::from_millis(10));
            }
            assert!(!handle.is_alive());
        }
    }
}
