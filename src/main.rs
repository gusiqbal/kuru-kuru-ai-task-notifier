// Task Bell: lists running Claude Code tasks in a faint overlay, then lights a task up and plays a sound when it ends.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    env, fs, io,
    io::{BufRead, BufReader, Cursor, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicU32, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rodio::{Decoder, DeviceSinkBuilder, Player};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewWindow,
    ipc::{InvokeBody, Request},
};
use tauri_plugin_window_state::{DEFAULT_FILENAME, StateFlags};

/// `~/.claude/sessions/<pid>.json`, which Claude Code rewrites whenever a task starts, blocks or ends.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    pid: u32,
    session_id: String,
    cwd: PathBuf,
    name: Option<String>,
    /// "derived" when nobody named the task and Claude calls it after its folder.
    name_source: Option<String>,
    /// What started Claude. For a script that is "sdk-cli", "sdk-ts" or "sdk-py".
    entrypoint: Option<String>,
    status: Option<String>,
    started_at: Option<u64>,
    prompted_at: Option<u64>,
    /// A process Claude keeps warm for the next task. It has no task yet.
    #[serde(default)]
    spare: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Running,
    /// Blocked until the user answers a question or a permission prompt.
    Waiting,
    Finished,
    /// The Claude process went away before the task was done.
    Stopped,
}

#[derive(Clone, PartialEq, Serialize)]
struct Row {
    id: String,
    #[serde(skip)]
    pid: u32,
    name: String,
    folder: String,
    phase: Phase,
    /// When the task ended, in milliseconds since 1970.
    ended: u64,
    /// Started by a script. Such a run closes itself as soon as it is done, too fast to be seen idle.
    #[serde(skip)]
    scripted: bool,
}

/// One limit of the Claude plan, under the names Claude Code gives it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Limit {
    /// How much is used, in per cent.
    utilization: Option<f64>,
    resets_at: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
struct Limits {
    five_hour: Option<Limit>,
    seven_day: Option<Limit>,
}

#[derive(Clone, Default, PartialEq, Serialize)]
struct View {
    rows: Vec<Row>,
    error: Option<String>,
    /// The plan usage or why there is none, and nothing until the first answer.
    usage: Option<Result<Limits, &'static str>>,
}

#[derive(Default)]
struct Tasks(Mutex<View>);

/// The parts of the resting overlay that are there to be pointed at, first the logos and the usage, then the cards of ended
/// tasks: left, top, width and height in points.
#[derive(Default)]
struct Parts(Mutex<[Vec<[f64; 4]>; 2]>);

/// Where `fit` left the window, and whether it hangs on the right and on the bottom edge of the screen there.
#[derive(Default)]
struct Hung(Mutex<Option<(PhysicalPosition<i32>, bool, bool)>>);

/// How long an ended task stays lit when nobody dismisses it, in milliseconds.
const LIT_FOR: u64 = 30_000;

impl Row {
    fn lit(&self) -> bool {
        matches!(self.phase, Phase::Finished | Phase::Stopped)
    }

    fn expired(&self, now: u64) -> bool {
        self.lit() && now >= self.ended + LIT_FOR
    }
}

impl View {
    fn lit(&self) -> bool {
        self.rows.iter().any(Row::lit)
    }
}

impl Session {
    /// What Claude is doing, or `None` when the turn is over. That includes "shell": the turn has ended but a background
    /// command still runs. A dev server would keep that status forever, so waiting for "idle" could miss the end.
    fn active(&self) -> Option<Phase> {
        match self.status.as_deref() {
            Some("busy") => Some(Phase::Running),
            Some("waiting") => Some(Phase::Waiting),
            _ => None,
        }
    }

    /// The name of the task's folder. A code, such as a commit hash, says nothing, so the nearest real name above it stands in.
    fn folder(&self) -> String {
        let code = |name: &str| name.len() >= 32 && name.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
        let mut names = self.cwd.ancestors().map(|p| p.file_name().unwrap_or(p.as_os_str()).to_string_lossy());
        let own = names.next().unwrap_or_default();
        let above = if code(&own) { names.find(|n| !code(n) && !n.starts_with('.')) } else { None };
        above.unwrap_or(own).into()
    }
}

/// The first line of what a task was asked, from the transcript Claude keeps beside the sessions folder.
// ponytail: reads up to a megabyte again every second while an unnamed task runs, keep the line if that ever shows in the CPU use.
fn first_prompt(sessions: &Path, s: &Session) -> Option<String> {
    let folder = s.cwd.to_str()?.replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    let file = sessions.with_file_name("projects").join(folder).join(format!("{}.jsonl", s.session_id));
    BufReader::new(fs::File::open(file).ok()?.take(1 << 20)).lines().map_while(Result::ok).find_map(|line| {
        let entry: Value = serde_json::from_str(&line).ok()?;
        if entry["type"] != "user" || entry["isMeta"] == true {
            return None;
        }
        let content = &entry["message"]["content"];
        let text = content.as_str().or_else(|| content.as_array()?.iter().find_map(|part| part["text"].as_str()))?;
        // Claude Code puts its own notes in angle brackets, the output of a command for example.
        let line = text.trim().lines().next().filter(|line| !line.starts_with('<'))?;
        Some(line.chars().take(200).collect())
    })
}

/// Reads the session files of live processes. The other two lists hold pids: files caught half-written, and files left
/// behind by a process that was killed. Claude deletes its file whenever it closes by itself.
fn scan(dir: &Path) -> io::Result<(Vec<Session>, Vec<u32>, Vec<u32>)> {
    let pids: Vec<u32> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json")?.parse().ok())
        .collect();
    let mut system = System::new().map_err(io::Error::other)?;
    let wanted: Vec<Pid> = pids.iter().map(|&p| Pid::from_u32(p)).collect();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&wanted), true, ProcessRefreshKind::nothing());

    let (mut sessions, mut unreadable, mut killed) = (vec![], vec![], vec![]);
    for pid in pids {
        let Some(process) = system.process(Pid::from_u32(pid)) else {
            killed.push(pid);
            continue;
        };
        let bytes = fs::read(dir.join(format!("{pid}.json"))).unwrap_or_default();
        match serde_json::from_slice::<Session>(&bytes) {
            // The pid of a file left behind can later belong to a newer, unrelated process.
            Ok(s) if s.spare || s.started_at.is_some_and(|t| t / 1000 + 5 < process.start_time()) => {}
            Ok(mut s) => {
                if s.name.is_none() || s.name_source.as_deref() == Some("derived") {
                    s.name = s.active().and_then(|_| first_prompt(dir, &s));
                }
                sessions.push(s);
            }
            Err(_) => unreadable.push(pid),
        }
    }
    // By age, because a folder has no order of its own and the list keeps the one it gets.
    sessions.sort_by_key(|s: &Session| s.prompted_at.or(s.started_at));
    Ok((sessions, unreadable, killed))
}

/// Folds one reading into the list and returns true when a task has just ended. Ended rows stay until dismissed, until
/// their time is up or until the task runs again, because Claude deletes the file of an idle session after a while.
// ponytail: pressing Stop in Claude also counts as an end, the session file does not say who ended the turn.
fn update(rows: &mut Vec<Row>, sessions: &[Session], unreadable: &[u32], killed: &[u32], now: u64) -> bool {
    for s in sessions {
        match (rows.iter_mut().find(|r| r.id == s.session_id), s.active()) {
            (Some(row), active) => {
                if let Some(name) = &s.name {
                    row.name = name.clone();
                }
                if let Some(phase) = active {
                    (row.pid, row.phase) = (s.pid, phase);
                }
            }
            (None, Some(phase)) => {
                let folder = s.folder();
                rows.push(Row {
                    id: s.session_id.clone(),
                    pid: s.pid,
                    name: s.name.clone().unwrap_or_else(|| folder.clone()),
                    folder,
                    phase,
                    ended: 0,
                    scripted: s.entrypoint.as_deref().is_some_and(|e| e.starts_with("sdk")),
                })
            }
            (None, None) => {}
        }
    }

    let mut ended = false;
    for row in rows.iter_mut().filter(|r| matches!(r.phase, Phase::Running | Phase::Waiting)) {
        // The same session can be open in two processes, so it is only over once none of them is working.
        let same = || sessions.iter().filter(|s| s.session_id == row.id);
        if unreadable.contains(&row.pid) || same().any(|s| s.active().is_some()) {
            continue;
        }
        // Anything else that is gone mid-task was closed by hand or killed.
        let closed_itself = row.scripted && !killed.contains(&row.pid);
        row.phase = if same().next().is_some() || closed_itself { Phase::Finished } else { Phase::Stopped };
        row.ended = now;
        ended = true;
    }
    ended
}

/// Follows the sessions folder and the pointer for as long as the app runs.
// ponytail: polls about six small files a second, a file watcher only pays off with hundreds of sessions.
fn watch(app: AppHandle) {
    let window = app.get_webview_window("main").expect("window is defined in tauri.conf.json");
    let claude = env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| env::home_dir().unwrap_or_default().join(".claude"));
    let (mut awake, mut clicked, mut through) = (false, false, false);
    for tick in 0u32.. {
        // WebKit reports no hover while another app has focus, so the overlay looks for the pointer itself.
        let pointer = pointer_on(&window);
        let shown = app.state::<Parts>().0.lock().unwrap().clone();
        let [on_logos, on_card] = shown.map(|parts| pointer.is_some_and(|at| parts.iter().any(|&part| holds(part, at))));
        // Opening moves the cards, so pointing at one does not open anything: its button would run away from the pointer.
        let opens = on_logos || (awake && pointer.is_some());
        let pointed = opens || on_card;
        // A click gives the overlay focus too, which must not keep the cards out once the pointer has left.
        let focused = window.is_focused().unwrap_or(false);
        clicked = focused && (clicked || pointed);
        let now_awake = opens || (focused && !clicked);
        if now_awake != awake {
            awake = now_awake;
            let _ = app.emit("awake", awake);
        }
        // The resting overlay shows nothing beside its logos, so there a click goes to the app below.
        let now_through = pointer.is_some() && !awake && !pointed;
        if now_through != through {
            through = now_through;
            let _ = window.set_ignore_cursor_events(through);
        }
        if tick % 8 == 0 {
            poll(&app, &claude.join("sessions"), pointed);
        }
        thread::sleep(Duration::from_millis(125));
    }
}

fn poll(app: &AppHandle, dir: &Path, pointed: bool) {
    let reading = scan(dir);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let ended = {
        let tasks = app.state::<Tasks>();
        let mut view = tasks.0.lock().unwrap();
        let before = view.clone();
        let mut ended = false;
        view.error = match &reading {
            Ok((sessions, unreadable, killed)) => {
                ended = update(&mut view.rows, sessions, unreadable, killed, now);
                None
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Some(format!("No {} folder yet. Start a task in Claude Code and it shows up here.", dir.display()))
            }
            Err(e) => Some(format!("Cannot read {}: {e}", dir.display())),
        };
        // Not while the pointer is on the overlay: a click aimed at a row that has just gone would land in the app below.
        if !pointed {
            view.rows.retain(|r| !r.expired(now));
        }
        // The last Dismiss button is gone, so a long sound would have nothing left to stop it.
        if before.lit() && !view.lit() {
            hush();
        }
        // Sent before the list is free again, here and below, so that an older one never arrives after a newer one.
        if *view != before {
            let _ = app.emit("tasks", &*view);
        }
        ended
    };
    if ended && let Some(sound) = chosen(app) {
        let _ = play(app, &sound);
    }
}

/// Reads the plan usage every five minutes for as long as the app runs.
// ponytail: also while no task runs, one reading takes 0.7 seconds of processor time.
fn follow_usage(app: AppHandle) {
    loop {
        let usage = plan_usage();
        let read = SystemTime::now();
        {
            let tasks = app.state::<Tasks>();
            let mut view = tasks.0.lock().unwrap();
            view.usage = Some(usage);
            let _ = app.emit("tasks", &*view);
        }
        // One long sleep would stand still with the computer and leave hours-old numbers up after it wakes.
        while read.elapsed().is_ok_and(|age| age < Duration::from_secs(300)) {
            thread::sleep(Duration::from_secs(60));
        }
    }
}

/// Asks Claude Code for the limits that its own /usage shows. It signs in by itself, so Task Bell never sees the login.
/// No model runs, so asking uses up nothing, and the session stays idle, so it is never listed as a task.
fn plan_usage() -> Result<Limits, &'static str> {
    // An app opened from the Finder does not get the PATH of a terminal.
    let own = env::home_dir().unwrap_or_default().join(".local/bin/claude").with_extension(env::consts::EXE_EXTENSION);
    let known = [own, "/opt/homebrew/bin/claude".into(), "/usr/local/bin/claude".into()];
    let mut command = Command::new(known.into_iter().find(|p| p.is_file()).unwrap_or("claude".into()));
    command
        .args(["-p", "--verbose", "--safe-mode", "--no-session-persistence"])
        .args(["--input-format", "stream-json", "--output-format", "stream-json"])
        .current_dir(env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // no console window
    let mut claude = command.spawn().map_err(|_| "Plan usage needs Claude Code for the terminal.")?;

    let question = r#"{"type":"control_request","request_id":"usage","request":{"subtype":"get_usage","skip_behaviors":true}}"#;
    let _ = writeln!(claude.stdin.take().expect("piped"), "{question}");
    let output = BufReader::new(claude.stdout.take().expect("piped"));
    let (found, answer) = mpsc::channel();
    thread::spawn(move || {
        let messages = output.lines().map_while(Result::ok).filter_map(|line| serde_json::from_str(&line).ok());
        messages.filter(|m: &Value| m["type"] == "control_response").for_each(|m| drop(found.send(m)));
    });
    let asked = Instant::now();
    while let Ok(None) = claude.try_wait() {
        if asked.elapsed() > Duration::from_secs(60) {
            let _ = claude.kill();
        }
        thread::sleep(Duration::from_millis(100));
    }
    limits(&answer.recv_timeout(Duration::from_secs(1)).unwrap_or_default())
}

/// Both limits, or neither for a sign-in without a plan.
fn limits(answer: &Value) -> Result<Limits, &'static str> {
    let usage = &answer["response"]["response"];
    if usage["rate_limits_available"] == false {
        return Ok(Limits::default());
    }
    Limits::deserialize(&usage["rate_limits"]).map_err(|_| "Cannot read plan usage. Next try in 5 minutes.")
}

/// Where the pointer is on the window, in points from the top left corner, and nothing while it is elsewhere.
fn pointer_on(window: &WebviewWindow) -> Option<(f64, f64)> {
    // macOS scales the pointer by the main screen and a window by its own screen. Windows has one pixel grid for all.
    let (pointer_scale, window_scale) = if cfg!(target_os = "macos") {
        (window.primary_monitor().ok()??.scale_factor(), window.scale_factor().ok()?)
    } else {
        (1., 1.)
    };
    let pointer = window.cursor_position().ok()?.to_logical::<f64>(pointer_scale);
    let at = window.outer_position().ok()?.to_logical::<f64>(window_scale);
    let size = window.outer_size().ok()?.to_logical::<f64>(window_scale);
    Some((pointer.x - at.x, pointer.y - at.y)).filter(|&point| holds([0., 0., size.width, size.height], point))
}

/// Whether the point is in the box, which is given as left, top, width and height.
fn holds([left, top, width, height]: [f64; 4], (x, y): (f64, f64)) -> bool {
    (left..left + width).contains(&x) && (top..top + height).contains(&y)
}

const PLAYABLE: [&str; 7] = ["aif", "aiff", "flac", "m4a", "mp3", "ogg", "wav"];
const NOT_PLAYABLE: &str = "Cannot play that file. MP3, M4A, WAV, AIFF, FLAC and Ogg Vorbis files work.";
const DEFAULT_SOUND: &str = if cfg!(windows) { "chimes.wav" } else { "Glass.aiff" };

fn system_sounds() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("Media")
    } else {
        "/System/Library/Sounds".into()
    }
}

fn data_dir(app: &AppHandle) -> PathBuf {
    app.path().app_data_dir().expect("the user has a home folder")
}

fn playable(file: &Path) -> bool {
    file.extension().is_some_and(|x| PLAYABLE.iter().any(|p| x.eq_ignore_ascii_case(p)))
}

fn sounds_in(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    files.retain(|f| playable(f));
    files.sort();
    files
}

/// The sound to play, or `None` when the user picked silence. A file that has since been deleted gives the default.
fn chosen(app: &AppHandle) -> Option<PathBuf> {
    let default = system_sounds().join(DEFAULT_SOUND);
    match fs::read_to_string(data_dir(app).join("sound.txt")) {
        Ok(path) if path.is_empty() => None,
        Ok(path) if Path::new(&path).is_file() => Some(path.into()),
        _ => Some(default),
    }
}

/// How loud the sound plays, in per cent. As loud as its file until somebody moves the bar.
fn volume(app: &AppHandle) -> u8 {
    fs::read_to_string(data_dir(app).join("volume.txt")).ok().and_then(|v| v.parse().ok()).unwrap_or(100)
}

/// What a volume in per cent does to the sound wave. Squared, because a wave of half the height sounds much louder than half.
fn gain(volume: u8) -> f32 {
    (f32::from(volume.min(100)) / 100.).powi(2)
}

fn decode(bytes: Vec<u8>) -> Result<Decoder<Cursor<Vec<u8>>>, String> {
    let length = bytes.len() as u64; // m4a files only open when the length is known
    let sound = Decoder::builder().with_data(Cursor::new(bytes)).with_byte_len(length).build();
    sound.map_err(|_| NOT_PLAYABLE.into())
}

/// Counts plays and stops. A player goes quiet as soon as its number is no longer the latest.
static LATEST: AtomicU32 = AtomicU32::new(0);

fn hush() -> u32 {
    LATEST.fetch_add(1, Relaxed) + 1
}

/// Plays a file once at the saved volume, replacing any sound that is still playing.
fn play(app: &AppHandle, file: &Path) -> Result<(), String> {
    let sound = decode(fs::read(file).map_err(|e| format!("Cannot open that sound: {e}"))?)?;
    let gain = gain(volume(app));
    let mine = hush();
    thread::spawn(move || {
        // Opened for each sound: an output kept open misses a switch to headphones and stops the computer sleeping.
        let mut device = match DeviceSinkBuilder::open_default_sink() {
            Ok(device) => device,
            Err(e) => return eprintln!("No sound output: {e}"),
        };
        device.log_on_drop(false);
        let player = Player::connect_new(device.mixer());
        player.set_volume(gain);
        player.append(sound);
        while !player.empty() && LATEST.load(Relaxed) == mine {
            thread::sleep(Duration::from_millis(50));
        }
    });
    Ok(())
}

#[tauri::command]
fn tasks(tasks: tauri::State<Tasks>) -> View {
    tasks.0.lock().unwrap().clone()
}

#[tauri::command]
fn dismiss(app: AppHandle, id: String) {
    hush();
    let tasks = app.state::<Tasks>();
    let mut view = tasks.0.lock().unwrap();
    view.rows.retain(|r| r.id != id);
    let _ = app.emit("tasks", &*view);
}

#[derive(Serialize)]
struct Sounds {
    yours: Vec<PathBuf>,
    system: Vec<PathBuf>,
    chosen: Option<PathBuf>,
    volume: u8,
    playable: [&'static str; PLAYABLE.len()],
}

#[tauri::command]
fn sounds(app: AppHandle) -> Sounds {
    Sounds {
        yours: sounds_in(&data_dir(&app).join("sounds")),
        system: sounds_in(&system_sounds()),
        chosen: chosen(&app),
        volume: volume(&app),
        playable: PLAYABLE,
    }
}

fn save(app: &AppHandle, file: &str, choice: &str) -> Result<(), String> {
    let dir = data_dir(app);
    fs::create_dir_all(&dir)
        .and_then(|_| fs::write(dir.join(file), choice))
        .map_err(|e| format!("Cannot save the choice: {e}"))
}

/// Saves a sound and plays it, so picking one is also how you hear it. An empty path means silence.
#[tauri::command]
fn choose(app: AppHandle, path: String) -> Result<(), String> {
    hush();
    if !path.is_empty() {
        play(&app, Path::new(&path))?;
    }
    save(&app, "sound.txt", &path)
}

/// Saves the volume and plays the chosen sound, so moving the bar is also how you hear it.
#[tauri::command]
fn set_volume(app: AppHandle, volume: u8) -> Result<(), String> {
    save(&app, "volume.txt", &volume.to_string())?;
    chosen(&app).map_or(Ok(()), |sound| play(&app, &sound))
}

/// Copies an uploaded file into the app's own folder and selects it. The body is the file, the `name` header its name.
#[tauri::command]
fn upload(app: AppHandle, request: Request<'_>) -> Result<(), String> {
    let name: String = request
        .headers()
        .get("name")
        .and_then(|v| serde_json::from_slice(v.as_bytes()).ok())
        .ok_or("That file has no name.")?;
    let (InvokeBody::Raw(bytes), Some(name)) = (request.body(), Path::new(&name).file_name()) else {
        return Err("That file is empty.".into());
    };
    let dir = data_dir(&app).join("sounds");
    let file = dir.join(name);
    if !playable(&file) {
        return Err(NOT_PLAYABLE.into());
    }
    // Checked before writing, so a broken file never replaces a good one with the same name.
    decode(bytes.clone())?;
    fs::create_dir_all(&dir)
        .and_then(|_| fs::write(&file, bytes))
        .map_err(|e| format!("Cannot save that sound: {e}"))?;
    choose(app, file.to_string_lossy().into())
}

/// Sizes the window to its content and grows it away from the nearest screen edges, so it never runs off the screen.
/// Answers with those two edges.
#[tauri::command]
fn fit(
    window: WebviewWindow,
    shown: tauri::State<Parts>,
    hung: tauri::State<Hung>,
    width: f64,
    height: f64,
    parts: Vec<[f64; 4]>,
    cards: Option<Vec<[f64; 4]>>,
) -> tauri::Result<[&'static str; 2]> {
    *shown.0.lock().unwrap() = [parts, cards.unwrap_or_default()];
    let (at, size, Some(screen)) = (window.outer_position()?, window.outer_size()?, window.current_monitor()?) else {
        return Ok(["right", "bottom"]);
    };
    let far = |at: i32, size: u32, screen_at: i32, screen: u32| at + size as i32 / 2 - screen_at > screen as i32 / 2;
    // Looked up anew only when somebody has dragged the window. A large card can carry its middle across the middle of the
    // screen, and the window would shrink towards the wrong edge when the card goes.
    let (right, bottom) = match *hung.0.lock().unwrap() {
        Some((left_at, right, bottom)) if left_at == at => (right, bottom),
        _ => (
            far(at.x, size.width, screen.position().x, screen.size().width),
            far(at.y, size.height, screen.position().y, screen.size().height),
        ),
    };
    let scale = window.scale_factor()?;
    let along = |at: i32, size: u32, wanted: f64, far: bool| {
        // Whole points first: macOS rounds a window up to them, and that would shift the far edge on every resize.
        let wanted = (wanted.ceil() * scale).ceil() as i32;
        (if far { at + size as i32 - wanted } else { at }, wanted as u32)
    };
    let (x, width) = along(at.x, size.width, width, right);
    let (y, height) = along(at.y, size.height, height, bottom);
    // Not without need, or it would pull at a window that is being dragged.
    if size != PhysicalSize::new(width, height) {
        window.set_size(PhysicalSize::new(width, height))?;
        window.set_position(PhysicalPosition::new(x, y))?;
    }
    *hung.0.lock().unwrap() = Some((PhysicalPosition::new(x, y), right, bottom));
    Ok([if right { "right" } else { "left" }, if bottom { "bottom" } else { "top" }])
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

/// Puts the window in the bottom right corner, clear of the Dock or taskbar.
fn dock(window: &WebviewWindow) -> tauri::Result<()> {
    let (size, Some(screen)) = (window.outer_size()?, window.primary_monitor()?) else { return Ok(()) };
    let area = screen.work_area();
    let gap = (12. * screen.scale_factor()) as i32;
    window.set_position(PhysicalPosition::new(
        area.position.x + area.size.width as i32 - size.width as i32 - gap,
        area.position.y + area.size.height as i32 - size.height as i32 - gap,
    ))
}

fn main() {
    tauri::Builder::default()
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_state_flags(StateFlags::POSITION | StateFlags::SIZE)
                .build(),
        )
        .manage(Tasks::default())
        .manage(Parts::default())
        .manage(Hung::default())
        .invoke_handler(tauri::generate_handler![tasks, dismiss, sounds, choose, set_volume, upload, fit, quit])
        .setup(|app| {
            // Without a Dock icon macOS lets the overlay float over full-screen apps too.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let window = app.get_webview_window("main").expect("window is defined in tauri.conf.json");
            if !app.path().app_config_dir()?.join(DEFAULT_FILENAME).exists() {
                dock(&window)?;
            }
            let (tasks, usage) = (app.handle().clone(), app.handle().clone());
            thread::spawn(move || watch(tasks));
            thread::spawn(move || follow_usage(usage));
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("cannot start Task Bell")
        .run(|_app, _event| {
            // Opening the app again brings the faint overlay to full contrast, also for keyboard use.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = _event
                && let Some(window) = _app.get_webview_window("main")
            {
                let _ = window.set_focus();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(pid: u32, id: &str, status: &str) -> Session {
        let json = format!(r#"{{"pid":{pid},"sessionId":"{id}","cwd":"/code/api","name":"Fix {id}","status":"{status}"}}"#);
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn rings_once_when_work_ends_and_never_before() {
        let mut rows = vec![];
        let mut see = |sessions: &[Session], unreadable: &[u32]| {
            let rang = update(&mut rows, sessions, unreadable, &[], 7);
            (rang, rows.iter().map(|r| r.phase).collect::<Vec<_>>())
        };
        use Phase::*;

        assert_eq!(see(&[session(1, "a", "idle")], &[]), (false, vec![]), "idle at launch is not a finish");
        assert_eq!(see(&[session(1, "a", "busy")], &[]), (false, vec![Running]));
        assert_eq!(see(&[], &[1]), (false, vec![Running]), "a half-written file is not a finish");
        assert_eq!(see(&[session(1, "a", "waiting")], &[]), (false, vec![Waiting]));
        assert_eq!(see(&[session(1, "a", "busy")], &[]), (false, vec![Running]));
        assert_eq!(see(&[session(1, "a", "idle")], &[]), (true, vec![Finished]));
        assert_eq!(see(&[session(1, "a", "idle")], &[]), (false, vec![Finished]), "rings once");
        assert_eq!(see(&[], &[]), (false, vec![Finished]), "stays lit after Claude removes the file");
        assert_eq!(see(&[session(2, "a", "busy")], &[]), (false, vec![Running]), "same task, new process");

        let twice = [session(2, "a", "busy"), session(3, "a", "idle")];
        assert_eq!(see(&twice, &[]), (false, vec![Running]), "one process still works on it");
        assert_eq!(see(&[session(2, "a", "shell")], &[]), (true, vec![Finished]), "turn over, dev server still up");
        assert_eq!(see(&[session(4, "b", "busy")], &[]), (false, vec![Finished, Running]));
        assert_eq!(see(&[], &[]), (true, vec![Finished, Stopped]), "process gone mid-task");
    }

    #[test]
    fn an_ended_task_stays_lit_for_thirty_seconds() {
        let mut rows = vec![];
        let mut expired = |status: &str, now: u64| {
            update(&mut rows, &[session(1, "a", status)], &[], &[], now);
            rows[0].expired(now)
        };
        assert!(!expired("busy", 0));
        assert!(!expired("idle", 1_000));
        assert!(!expired("idle", 30_999));
        assert!(expired("idle", 31_000));
        assert!(!expired("busy", 90_000), "a running task never goes, however long ago it last ended");
        assert!(!expired("idle", 95_000), "ending again starts the time again");
    }

    #[test]
    fn a_scripted_run_finishes_by_closing_itself() {
        let end = |entrypoint: &str, killed: &[u32]| {
            let run = Session { entrypoint: Some(entrypoint.into()), ..session(1, "a", "busy") };
            let mut rows = vec![];
            update(&mut rows, &[run], &[], &[], 7);
            assert!(update(&mut rows, &[], &[], killed, 8), "rings");
            rows[0].phase
        };
        assert_eq!(end("sdk-cli", &[]), Phase::Finished);
        assert_eq!(end("sdk-cli", &[1]), Phase::Stopped, "killed, its file is still there");
        assert_eq!(end("claude-desktop", &[]), Phase::Stopped, "closed by hand");
    }

    #[test]
    fn an_unnamed_run_shows_its_first_prompt_and_a_real_folder() {
        let code = "0dd7d802e663c9a772d22efc896a5f437fe78b1a3b2cf593adcdfde1c25796bc";
        let run = Session { cwd: format!("/code/reviews/.worktrees/{code}").into(), ..session(1, "a", "busy") };
        assert_eq!(run.folder(), "reviews");
        assert_eq!(Session { cwd: "/home/.claude".into(), ..session(1, "a", "busy") }.folder(), ".claude");

        let home = env::temp_dir().join(format!("task-bell-{}", std::process::id()));
        let folder = home.join(format!("projects/-code-reviews--worktrees-{code}"));
        fs::create_dir_all(&folder).unwrap();
        let transcript = r#"{"type":"attachment"}
            {"type":"user","isMeta":true,"message":{"content":"A note"}}
            {"type":"user","message":{"content":"<command-name>/clear</command-name>"}}
            {"type":"user","message":{"content":[{"type":"image"},{"type":"text","text":"\nReview PR 915\nand post it"}]}}"#;
        fs::write(folder.join("a.jsonl"), transcript).unwrap();
        let prompt = first_prompt(&home.join("sessions"), &run);
        fs::remove_dir_all(home).unwrap();
        assert_eq!(prompt.as_deref(), Some("Review PR 915"));
    }

    #[test]
    fn reads_both_limits_from_the_answer_or_says_why_not() {
        let read = |usage: &str| {
            let answer = format!(r#"{{"type":"control_response","response":{{"subtype":"success","response":{usage}}}}}"#);
            limits(&serde_json::from_str(&answer).unwrap())
        };
        let both = r#"{"rate_limits_available":true,"rate_limits":{"extra_usage":null,
            "five_hour":{"utilization":81,"resets_at":"2026-12-24T11:20:00+00:00","locked_reason":null},
            "seven_day":{"utilization":60.5,"resets_at":null}}}"#;
        let limit = |used, resets_at: Option<&str>| Some(Limit { utilization: Some(used), resets_at: resets_at.map(str::to_owned) });
        let (five_hour, seven_day) = (limit(81., Some("2026-12-24T11:20:00+00:00")), limit(60.5, None));
        assert_eq!(read(both), Ok(Limits { five_hour, seven_day }));
        assert_eq!(read(r#"{"rate_limits_available":false,"rate_limits":null}"#), Ok(Limits::default()), "no plan");
        assert!(read(r#"{"rate_limits_available":true,"rate_limits":null}"#).unwrap_err().starts_with("Cannot read"));
        assert!(limits(&Value::Null).unwrap_err().starts_with("Cannot read"), "no answer at all");
    }

    #[test]
    fn the_volume_goes_from_silence_to_the_loudness_of_the_file_and_no_further() {
        assert_eq!([0, 50, 100, 255].map(gain), [0., 0.25, 1., 1.]);
    }

    #[test]
    fn plays_every_system_sound_and_refuses_other_files() {
        let system = sounds_in(&system_sounds());
        assert!(system.contains(&system_sounds().join(DEFAULT_SOUND)));
        for file in system {
            assert!(decode(fs::read(&file).unwrap()).unwrap().next().is_some(), "{}", file.display());
        }
        assert!(decode(include_bytes!("../tests/tone.m4a").to_vec()).is_ok());
        assert!(decode(b"not a sound".to_vec()).is_err());
        assert!(decode(include_bytes!("../icons/icon.png").to_vec()).is_err());
    }
}
