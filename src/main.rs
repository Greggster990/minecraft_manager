use std::process::Command;
use std::result::Result;
use std::env;
use std::net::{TcpStream, SocketAddr};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::thread::{sleep, spawn};
use std::fs;
use std::path::Path;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use serde::{Serialize, Deserialize};

fn retry<T, E, F>(mut f: F, attempts: usize, delay_ms: u64) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    let mut last_err: Option<E> = None;
    for i in 0..attempts {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                last_err = Some(e);
                if i + 1 < attempts {
                    sleep(Duration::from_millis(delay_ms));
                }
            }
        }
    }
    Err(last_err.expect("retry: no error captured"))
}

fn get_server_path() -> Result<String, Box<dyn std::error::Error>> {
    match env::var("SERVER_PATH") {
        Ok(path) => Ok(path),
        Err(_) => Err("SERVER_PATH not set".into()),
    }
}

fn get_server_ip() -> Result<String, Box<dyn std::error::Error>> {
    match env::var("SERVER_IP") {
        Ok(ip) => Ok(ip),
        Err(_) => Err("SERVER_IP not set".into()),
    }
}

fn create_server() {
    // Try to get the server path with retries, logging errors and backing off
    let server_path = match retry(|| get_server_path(), 5, 1000) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Failed to get server path after retries: {}", e);
            return; // don't panic; skip starting for now
        }
    };

    let spawn_res = retry(
        || {
            Command::new("screen")
                .arg("-dmS")
                .arg("minecraft")
                .arg("java")
                .arg("-Xmx12G")
                .arg("-Xms12G")
                .arg("-XX:+UseG1GC")
                .arg("-jar")
                .arg(&server_path)
                .arg("nogui")
                .spawn()
                .map(|_| ())
                .map_err(|e| e)
        },
        5,
        1000,
    );

    if let Err(e) = spawn_res {
        eprintln!("Failed to start server after retries: {}", e);
    }
}

fn stop_server() {
    // Try to stop the existing screen; if it fails, log and continue
    let cmd = r#"screen -S minecraft -X stuff "stop$(printf '\r')""#;
    if let Err(e) = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .spawn()
    {
        eprintln!("Warning: failed to stop existing screen session: {}", e);
    }
}

fn recreate_server() {
    stop_server();
    create_server();
}

fn poll_server() {
    let addr = get_server_ip().unwrap();
    loop {
        sleep(Duration::from_secs(90)); //Needs to be at least 90 while the server is starting up
        if !is_minecraft_listening(&addr) {
            // Before rapid retries, check if a screen session named "minecraft" exists.
            // If it does not exist, the server/screen likely quit; recreate immediately.
            if !screen_session_exists("minecraft") {
                eprintln!("Health check failed and no 'minecraft' screen session found; recreating immediately.");
                recreate_server();
                continue;
            }

            // Transient retries over ~20 seconds before attempting restart
            let mut ok = false;
            let quick_attempts = 10;
            let quick_delay = Duration::from_secs(2);
            for i in 1..=quick_attempts {
                eprintln!("Health check failed ({} / {}), retrying in {:?}...", i, quick_attempts, quick_delay);
                sleep(quick_delay);
                if is_minecraft_listening(&addr) {
                    ok = true;
                    eprintln!("Server responded on retry attempt {}. Skipping restart.", i);
                    break;
                }
            }
            if !ok {
                eprintln!("Server not listening after {} quick retries (~20s); attempting to recreate screen session...", quick_attempts);
                recreate_server();
            }
        }
    }
}

fn is_minecraft_listening(addr: &str) -> bool {
    let parsed: Result<SocketAddr, _> = addr.parse();
    let addr = match parsed {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Invalid address '{}': {}", addr, e);
            return false;
        }
    };
    TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok()
}

fn screen_session_exists(name: &str) -> bool {
    // Use `screen -ls` and check if the session name appears in the output.
    // This is robust across screen versions and doesn't attach.
    match Command::new("screen").arg("-ls").output() {
        Ok(out) => {
            if !out.status.success() {
                eprintln!("Warning: 'screen -ls' exited with status {:?}", out.status.code());
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            stdout.lines().any(|line| line.contains(name))
        }
        Err(e) => {
            eprintln!("Warning: failed to execute 'screen -ls': {}", e);
            false
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct AppConfig {
    last_start_epoch: i64,
}

fn config_path() -> &'static str {
    "server_config.json"
}

fn now_epoch() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::from_secs(0)).as_secs() as i64
}

fn load_or_create_config() -> AppConfig {
    let path = config_path();
    if Path::new(path).exists() {
        match fs::read_to_string(path) {
            Ok(s) => serde_json::from_str::<AppConfig>(&s).unwrap_or(AppConfig { last_start_epoch: now_epoch() }),
            Err(_) => AppConfig { last_start_epoch: now_epoch() },
        }
    } else {
        let cfg = AppConfig { last_start_epoch: now_epoch() };
        let _ = save_config(&cfg);
        cfg
    }
}

fn save_config(cfg: &AppConfig) -> std::io::Result<()> {
    let s = serde_json::to_string_pretty(cfg).unwrap_or("{}".to_string());
    fs::write(config_path(), s)
}

fn send_screen_say(msg: &str) {
    let cmd = format!(
        "screen -S minecraft -X stuff \"say {}$(printf '\r')\"",
        msg.replace('"', "'")
    );
    if let Err(e) = Command::new("sh").arg("-c").arg(&cmd).spawn() {
        eprintln!("Failed to announce to screen: {}", e);
    }
}

fn schedule_weekly_restart_if_needed(restarting_flag: Arc<AtomicBool>) {
    let cfg = load_or_create_config();
    let week_secs: i64 = 7 * 24 * 60 * 60;
    let now = now_epoch();
    if now - cfg.last_start_epoch >= week_secs {
        if restarting_flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            eprintln!("Weekly threshold passed; scheduling 60-minute restart countdown.");
            spawn(move || {
                // Announcement schedule
                let schedule: &[(i64, &str)] = &[
                    (60, "Server Regularly Shutting down in 60 minutes!"),
                    (45, "Server Regularly Shutting down in 45 minutes!"),
                    (30, "Server Regularly Shutting down in 30 minutes!"),
                    (15, "Server Regularly Shutting down in 15 minutes!"),
                    (10, "Server Regularly Shutting down in 10 minutes!"),
                    (5,  "Server Regularly Shutting down in 5 minutes!"),
                ];

                // Start countdown from 60 minutes
                for minutes_left in (1..=60).rev() {
                    // Announce at specific marks
                    for (mark, text) in schedule {
                        if *mark == minutes_left {
                            send_screen_say(text);
                        }
                    }
                    if minutes_left <= 4 {
                        send_screen_say(&format!("Server Regularly Shutting down in {} minute{}!", minutes_left, if minutes_left==1{""} else{"s"}));
                    }
                    sleep(Duration::from_secs(30));
                }

                // 30 seconds before final stop
                send_screen_say("Server Regularly Shutting down in 30 seconds!");
                sleep(Duration::from_secs(30));

                // Save new restart time
                let new_cfg = AppConfig { last_start_epoch: now_epoch() };
                if let Err(e) = save_config(&new_cfg) { eprintln!("Failed to save config before stop: {}", e); }

                // Issue stop
                stop_server();

                // Release flag so a future schedule can run if needed after restart
                restarting_flag.store(false, Ordering::SeqCst);
            });
        }
    }
}

fn main() {
    // Ensure config exists / load
    let _ = load_or_create_config();

    if screen_session_exists("minecraft") {
        eprintln!("Found existing 'minecraft' screen session; skipping initial start.");
    } else {
        create_server();
        // Update last start time on create
        let _ = save_config(&AppConfig { last_start_epoch: now_epoch() });
    }

    // Start weekly check in parallel of polling loop
    let restarting = Arc::new(AtomicBool::new(false));
    {
        let flag = restarting.clone();
        spawn(move || loop {
            schedule_weekly_restart_if_needed(flag.clone());
            sleep(Duration::from_secs(60));
        });
    }

    poll_server();
}
