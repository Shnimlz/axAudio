mod source;
mod ui;
use crate::{
    dsp::{DspParams, presets::list_builtin_presets},
    handlers,
    models::PlayerKey,
    state::AppState,
};
use axum::{Json, extract::State};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use source::Source;
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const HELP: &str = "axAudio · música sin Discord

  musica
  musica \"artista y canción\"
  musica [--preset NOMBRE] ARCHIVO_O_URL [...]
  musica --wav SALIDA.wav [--preset NOMBRE] ARCHIVO_O_URL
  musica --presets

Espacio pausa · ← → preset · B original/DSP · + − volumen
A encolar · N siguiente · R reiniciar · D ajustes DSP en JSON · Q salir

La reproducción usa Songbird, el DSP de axAudio y paplay. FFmpeg solo para WAV.";

#[derive(Default)]
struct Options {
    queue: Vec<String>,
    wav: Option<PathBuf>,
    preset: Option<String>,
}
fn options() -> Result<Option<Options>> {
    let mut opt = Options::default();
    let mut args = env::args().skip(2);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                writeln!(io::stdout().lock(), "{HELP}")?;
                return Ok(None);
            }
            "--presets" => {
                let mut out = io::stdout().lock();
                for (name, desc) in list_builtin_presets() {
                    if let Err(e) = writeln!(out, "{name:16} {desc}") {
                        if e.kind() == io::ErrorKind::BrokenPipe {
                            break;
                        }
                        return Err(e.into());
                    }
                }
                return Ok(None);
            }
            "--preset" => opt.preset = Some(args.next().ok_or("Falta el nombre del preset")?),
            "--wav" => opt.wav = Some(args.next().ok_or("Falta la ruta WAV")?.into()),
            "--" => {
                opt.queue.extend(args);
                break;
            }
            s if s.starts_with('-') => {
                return Err(format!("Opción desconocida {s}. Usa musica --help").into());
            }
            _ => opt.queue.push(arg),
        }
    }
    if let Some(path) = &opt.wav {
        if opt.queue.len() != 1 {
            return Err("La exportación requiere una pista".into());
        }
        if path.exists() {
            return Err("El archivo de salida ya existe".into());
        }
    }
    Ok(Some(opt))
}

#[derive(Default)]
struct Block {
    position: Option<f64>,
    rate: u32,
    left: Vec<f32>,
    right: Vec<f32>,
}

struct Output(Child);
impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Output {
    fn open(rate: u32, wav: Option<&Path>) -> Result<Self> {
        let mut cmd = if let Some(path) = wav {
            let mut c = Command::new("ffmpeg");
            c.args([
                "-nostdin",
                "-n",
                "-v",
                "error",
                "-f",
                "f32le",
                "-ar",
                &rate.to_string(),
                "-ac",
                "2",
                "-i",
                "pipe:0",
                "-f",
                "wav",
            ])
            .arg(std::path::absolute(path)?);
            c
        } else {
            let mut c = Command::new("paplay");
            c.args([
                "--raw",
                "--format=float32le",
                "--channels=2",
                "--latency-msec=60",
                "--client-name=axAudio",
                "--stream-name=musica",
            ])
            .arg(format!("--rate={rate}"))
            .stderr(Stdio::null());
            c
        };
        let program = cmd.get_program().to_string_lossy().into_owned();
        Ok(Self(
            cmd.stdin(Stdio::piped())
                .spawn()
                .map_err(|e| format!("{program}: {e}"))?,
        ))
    }
    fn send(&mut self, block: &mut Block, volume: u8) -> Result<()> {
        let mut bytes = Vec::with_capacity(8 * block.left.len());
        for (l, r) in block.left.iter_mut().zip(&mut block.right) {
            for x in [l, r] {
                if !x.is_finite() {
                    return Err("Muestra no finita en el DSP".into());
                }
                *x = (*x * volume as f32 / 100.).clamp(-1., 1.);
                bytes.extend_from_slice(&x.to_le_bytes());
            }
        }
        self.0.stdin.as_mut().unwrap().write_all(&bytes)?;
        Ok(())
    }
    fn finish(mut self) -> Result<()> {
        drop(self.0.stdin.take());
        if !self.0.wait()?.success() {
            return Err("Falló la salida de audio".into());
        }
        Ok(())
    }
}

struct Editor {
    dsp: bool,
    text: String,
    error: Option<String>,
}
struct Deck {
    editor: Option<Editor>,
    duration: Option<u64>,
    title: String,
    seconds: f64,
    params: Arc<RwLock<DspParams>>,
    saved: Option<DspParams>,
    names: Vec<String>,
    preset: usize,
    custom: bool,
    paused: bool,
    volume: u8,
    index: usize,
}
impl Deck {
    async fn apply(&mut self, state: &AppState, name: &str) -> Result<()> {
        let payload =
            serde_json::from_value(serde_json::json!({"guild_id":0,"bot_id":1,"preset":name}))?;
        let _ = handlers::preset_apply(State(state.clone()), Json(payload))
            .await
            .map_err(|(_, body)| body.0.message.unwrap_or_default())?;
        self.preset = self
            .names
            .iter()
            .position(|s| s == name)
            .ok_or("Preset desconocido")?;
        self.saved = None;
        self.custom = false;
        Ok(())
    }
    async fn configure(&mut self, state: &AppState, json: &str) -> Result<()> {
        let mut v: serde_json::Value = serde_json::from_str(json)?;
        let obj = v.as_object_mut().ok_or("Se esperaba un objeto JSON")?;
        obj.insert("guild_id".into(), 0.into());
        obj.insert("bot_id".into(), 1.into());
        let payload: crate::models::DspPayload = serde_json::from_value(v)?;
        if payload.dolby_bands.as_ref().is_some_and(|g| g.len() != 20)
            || payload.iso31_bands.as_ref().is_some_and(|g| g.len() != 31)
        {
            return Err("Se requieren 20 bandas Dolby o 31 ISO".into());
        }
        let version = self.params.read().unwrap().version;
        let _ = handlers::player_dsp(State(state.clone()), Json(payload))
            .await
            .map_err(|(_, body)| body.0.message.unwrap_or_default())?;
        if self.params.read().unwrap().version == version {
            return Err("No se reconoció ningún ajuste DSP".into());
        }
        self.saved = None;
        self.custom = true;
        Ok(())
    }
    fn toggle(&mut self) {
        let mut p = self.params.write().unwrap_or_else(|e| e.into_inner());
        if let Some(saved) = self.saved.take() {
            p.replace_with(saved);
        } else {
            self.saved = Some(p.clone());
            p.replace_with(DspParams::default());
        }
    }
}

enum Action {
    Next,
    Restart,
    Quit,
}

async fn play(
    mut source: Source,
    state: &AppState,
    deck: &mut Deck,
    opt: &mut Options,
    screen: &mut Option<ui::Screen>,
) -> Result<Action> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    std::thread::spawn(move || {
        loop {
            let block = source.read().map_err(|e| e.to_string());
            let done = !matches!(block, Ok(Some(_)));
            if tx.blocking_send(block).is_err() || done {
                break;
            }
        }
    });
    let mut output: Option<Output> = None;
    let mut deadline = Instant::now();
    let mut block = Block::default();
    loop {
        let now = Instant::now();
        if !deck.paused && (screen.is_none() || now >= deadline) {
            let incoming = if screen.is_none() {
                rx.recv().await
            } else {
                match rx.try_recv() {
                    Ok(v) => Some(v),
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        return Err("Decodificador detenido".into());
                    }
                    Err(_) => None,
                }
            };
            if let Some(incoming) = incoming {
                let Some(next) = incoming? else {
                    let Some(sink) = output else {
                        return Err("No se recibieron muestras".into());
                    };
                    sink.finish()?;
                    return Ok(Action::Next);
                };
                if block.rate != 0 && block.rate != next.rate {
                    return Err("Cambio de frecuencia dentro de una pista".into());
                }
                if block.rate != next.rate {
                    output = Some(Output::open(next.rate, opt.wav.as_deref())?);
                }
                block = next;
                output.as_mut().unwrap().send(&mut block, deck.volume)?;
                let dt = block.left.len() as f64 / block.rate as f64;
                deck.seconds += dt;
                deadline =
                    deadline.max(now - Duration::from_millis(30)) + Duration::from_secs_f64(dt);
            }
        }
        let Some(ui) = screen else {
            continue;
        };
        if block.rate > 0 {
            ui.draw(deck, &block, opt.queue.len())?;
        }
        let delay = if deck.paused {
            Duration::from_millis(50)
        } else {
            deadline
                .saturating_duration_since(Instant::now())
                .clamp(Duration::from_millis(1), Duration::from_millis(20))
        };
        if !event::poll(delay)? {
            continue;
        }
        let Event::Key(k) = event::read()? else {
            continue;
        };
        if k.kind == KeyEventKind::Release {
            continue;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return Ok(Action::Quit);
        }
        if let Some(mut edit) = deck.editor.take() {
            match k.code {
                KeyCode::Esc => continue,
                KeyCode::Enter => {
                    if edit.text.trim().is_empty() {
                        continue;
                    }
                    if !edit.dsp {
                        opt.queue.push(edit.text.trim().to_owned());
                        continue;
                    }
                    match deck.configure(state, &edit.text).await {
                        Ok(()) => continue,
                        Err(e) => edit.error = Some(e.to_string()),
                    }
                }
                KeyCode::Backspace => {
                    edit.text.pop();
                    edit.error = None;
                }
                KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    edit.text.clear()
                }
                KeyCode::Char(c) if !c.is_control() => edit.text.push(c),
                _ => {}
            }
            deck.editor = Some(edit);
            continue;
        }
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(Action::Quit),
            KeyCode::Char(' ') => deck.paused = !deck.paused,
            KeyCode::Char('+' | '=') => deck.volume = (deck.volume + 5).min(100),
            KeyCode::Char('-') => deck.volume = deck.volume.saturating_sub(5),
            KeyCode::Char('r') => return Ok(Action::Restart),
            KeyCode::Char('n') => return Ok(Action::Next),
            KeyCode::Char('b') => deck.toggle(),
            KeyCode::Left | KeyCode::Right => {
                let count = deck.names.len();
                let i = (deck.preset
                    + if k.code == KeyCode::Left {
                        count - 1
                    } else {
                        1
                    })
                    % count;
                deck.apply(state, &deck.names[i].clone()).await?;
            }
            KeyCode::Char(c @ ('a' | 'd')) => {
                deck.editor = Some(Editor {
                    dsp: c == 'd',
                    text: String::new(),
                    error: None,
                });
            }
            _ => {}
        }
    }
}

pub fn run() -> Result<()> {
    let Some(opt) = options()? else { return Ok(()) };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(session(opt))
}
async fn session(mut opt: Options) -> Result<()> {
    let interactive = opt.wav.is_none();
    if interactive && (!io::stdin().is_terminal() || !io::stdout().is_terminal()) {
        return Err("Se requiere una terminal interactiva. También puedes usar --wav".into());
    }
    let state = AppState::new();
    let mut names: Vec<_> = list_builtin_presets()
        .into_iter()
        .map(|(name, _)| name.to_owned())
        .collect();
    for name in state.list_custom_presets() {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let mut deck = Deck {
        editor: None,
        duration: None,
        title: String::new(),
        seconds: 0.,
        params: state.get_dsp_params(PlayerKey::new(0, 1)),
        saved: None,
        names,
        preset: 0,
        custom: false,
        paused: false,
        volume: if interactive { 40 } else { 100 },
        index: 0,
    };
    deck.apply(&state, opt.preset.as_deref().unwrap_or("flat"))
        .await?;
    let mut screen = interactive.then(ui::Screen::open).transpose()?;
    let mut hint = "Título y artista, URL o ruta de archivo".to_string();
    let mut restarting = false;
    'session: loop {
        if deck.index >= opt.queue.len() {
            deck.editor = None;
            let Some(ui) = &mut screen else {
                break;
            };
            let Some(query) = ui.prompt("¿Qué quieres escuchar?", &hint)? else {
                break;
            };
            opt.queue.push(query);
        }
        let restart = std::mem::take(&mut restarting);
        let query = opt.queue[deck.index].clone();
        if let Some(ui) = &mut screen {
            ui.message(
                "Resolviendo y abriendo pista…",
                "Esc cancelar · Q salir",
                false,
            )?;
        }
        let mut source = {
            let open = Source::open(&state, deck.params.clone(), &query);
            tokio::pin!(open);
            loop {
                tokio::select! {
                    res = &mut open => match res {
                        Ok(source) => break source,
                        Err(e) if interactive => {
                            hint = format!("Error · {e}");
                            deck.index += 1;
                            continue 'session;
                        }
                        Err(e) => return Err(e),
                    },
                    _ = tokio::time::sleep(Duration::from_millis(50)), if interactive => {
                        if event::poll(Duration::ZERO)? && let Event::Key(k) = event::read()? {
                            if k.code == KeyCode::Char('q') || k.modifiers.contains(KeyModifiers::CONTROL) {
                                return Ok(());
                            }
                            if k.code == KeyCode::Esc {
                                deck.index += 1;
                                continue 'session;
                            }
                        }
                    }
                }
            }
        };
        if interactive && !restart && !source.pending.is_empty() {
            opt.queue
                .splice(deck.index + 1..deck.index + 1, source.pending.drain(..));
        }
        deck.duration = source.duration;
        deck.title = source.title.clone();
        deck.seconds = 0.;
        deck.paused = false;
        hint = "Cola terminada · Elige otra canción".into();
        let result = play(source, &state, &mut deck, &mut opt, &mut screen).await;
        match result {
            Ok(Action::Next) => deck.index += 1,
            Ok(Action::Restart) => restarting = true,
            Ok(Action::Quit) => break,
            Err(e) if interactive => {
                hint = format!("Error · {e}");
                deck.index += 1;
            }
            Err(e) => return Err(e),
        }
        if !interactive {
            writeln!(
                io::stdout().lock(),
                "{} · {:.2} s · {}",
                ui::clean(&deck.title),
                deck.seconds,
                ui::clean(&deck.names[deck.preset])
            )?;
            break;
        }
    }
    Ok(())
}
