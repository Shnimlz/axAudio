use super::{Block, Deck, Result};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    execute, queue,
    style::{Color, Print, ResetColor, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{
    io::{self, Write},
    process::Command,
    time::{Duration, Instant},
};

const GREEN: Color = Color::Rgb {
    r: 174,
    g: 221,
    b: 137,
};
const GOLD: Color = Color::Rgb {
    r: 250,
    g: 205,
    b: 142,
};
const PINK: Color = Color::Rgb {
    r: 252,
    g: 147,
    b: 177,
};
const DIM: Color = Color::Rgb {
    r: 151,
    g: 157,
    b: 170,
};
const WHITE: Color = Color::Rgb {
    r: 232,
    g: 231,
    b: 223,
};
const BANDS: usize = 32;

pub(super) struct Screen {
    refresh: Instant,
    levels: [f32; BANDS],
    sink: String,
}
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), ResetColor, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}
fn db(peak: f32) -> f32 {
    20. * peak.max(0.0001).log10()
}
fn meter(samples: &[f32], width: usize) -> String {
    let peak = samples.iter().fold(0f32, |a, v| a.max(v.abs()));
    let level = db(peak);
    let lit = ((1. + level / 60.).clamp(0., 1.) * width as f32).round() as usize;
    format!(
        "{}{}  {level:5.1} dBFS",
        "━".repeat(lit),
        "─".repeat(width - lit)
    )
}

// Goertzel on a Hann window. Keep channel powers separate for out-of-phase signals.
fn spectrum(block: &Block, levels: &mut [f32; BANDS]) {
    let n = block.left.len().min(960);
    if n < 2 {
        return;
    }
    let mut frame = [[0.; 2]; 960];
    for (i, pair) in frame[..n].iter_mut().enumerate() {
        let w = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (n - 1) as f32).cos();
        *pair = [block.left[i] * w, block.right[i] * w];
    }
    for (k, level) in levels.iter_mut().enumerate() {
        let freq = 60. * (16000f32 / 60.).powf(k as f32 / (BANDS - 1) as f32);
        let coeff = 2. * (std::f32::consts::TAU * freq / block.rate as f32).cos();
        let mut power = 0.;
        for ch in 0..2 {
            let (mut a, mut b) = (0., 0.);
            for sample in &frame[..n] {
                (a, b) = (sample[ch] + coeff * a - b, a);
            }
            power += a * a + b * b - coeff * a * b;
        }
        let gain = (power.max(0.) * 0.5).sqrt() * 4. / n as f32;
        *level = ((*level) * 0.82).max(((db(gain) + 78.) / 72.).clamp(0., 1.));
    }
}

pub(super) fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

impl Screen {
    pub(super) fn message(&mut self, title: &str, hint: &str, editing: bool) -> Result<()> {
        let (cols, rows) = terminal::size()?;
        let w = cols.saturating_sub(6).min(78) as usize;
        let x = (cols - w as u16) / 2;
        let y = (rows / 2).saturating_sub(5);
        let hint = clean(hint);
        let mut out = io::stdout();
        execute!(
            out,
            Clear(ClearType::All),
            MoveTo(x, y),
            SetForegroundColor(GOLD),
            Print("▂▅▇▃  axAudio   /   MUSICA"),
            MoveTo(x, y + 1),
            SetForegroundColor(DIM),
            Print("─".repeat(w)),
            MoveTo(x, y + 3),
            SetForegroundColor(WHITE),
            Print(title),
            MoveTo(x, y + 4),
            SetForegroundColor(if hint.starts_with("Error") { PINK } else { DIM }),
            Print(hint.chars().take(w).collect::<String>()),
            MoveTo(x, y + 5),
            Print(hint.chars().skip(w).take(w).collect::<String>()),
            MoveTo(x, y + 8),
            SetForegroundColor(GREEN),
            Print(if !editing {
                ""
            } else {
                "Enter aceptar   ·   Esc cancelar"
            })
        )?;
        if self.sink == "auto_null" {
            execute!(
                out,
                MoveTo(x, y + 10),
                SetForegroundColor(PINK),
                Print("! Dummy Output · sin salida física")
            )?;
        }
        self.refresh = Instant::now();
        Ok(())
    }
    pub(super) fn prompt(&mut self, title: &str, hint: &str) -> Result<Option<String>> {
        use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
        self.message(title, hint, true)?;
        let mut text = String::new();
        loop {
            let (cols, rows) = terminal::size()?;
            let w = cols.saturating_sub(6).min(78);
            let visible = text
                .chars()
                .rev()
                .take(w.saturating_sub(4) as usize)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>();
            execute!(
                io::stdout(),
                MoveTo((cols - w) / 2, (rows / 2).saturating_sub(5) + 6),
                Clear(ClearType::CurrentLine),
                SetForegroundColor(GREEN),
                Print("❯ "),
                SetForegroundColor(WHITE),
                Print(visible),
                Print("▏")
            )?;
            match event::read()? {
                Event::Resize(..) => self.message(title, hint, true)?,
                Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                    KeyCode::Esc => break,
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => break,
                    KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        text.clear()
                    }
                    KeyCode::Char(c) if !c.is_control() => text.push(c),
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    KeyCode::Enter if !text.trim().is_empty() => {
                        execute!(io::stdout(), Clear(ClearType::All))?;
                        return Ok(Some(text.trim().to_owned()));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        execute!(io::stdout(), Clear(ClearType::All))?;
        Ok(None)
    }

    pub(super) fn open() -> Result<Self> {
        let sink = Command::new("pactl")
            .arg("get-default-sink")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect()
            })
            .unwrap_or_else(|| "predeterminada".into());
        terminal::enable_raw_mode()?;
        let screen = Self {
            refresh: Instant::now(),
            levels: [0.; BANDS],
            sink,
        };
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        Ok(screen)
    }
    pub(super) fn draw(&mut self, deck: &Deck, block: &Block, total: usize) -> Result<()> {
        if Instant::now() < self.refresh {
            return Ok(());
        }
        self.refresh = Instant::now() + Duration::from_millis(45);
        if !deck.paused {
            spectrum(block, &mut self.levels);
        }
        let (cols, rows) = terminal::size()?;
        let mut out = io::stdout().lock();
        if cols < 48 || rows < 14 {
            execute!(
                out,
                MoveTo(0, 0),
                Clear(ClearType::All),
                Print("axAudio · mínimo 48 × 14 · Q salir")
            )?;
            return Ok(());
        }
        let w = (cols as usize - 4).min(86);
        let h = (rows as usize - 13).min(9);
        let mut y = (rows - h as u16 - 13) / 2;
        let x = (cols - w as u16) / 2;
        let mut line = |color: Color, text: String| -> io::Result<()> {
            let text: String = text.chars().take(w).collect();
            queue!(
                out,
                MoveTo(x, y),
                Clear(ClearType::CurrentLine),
                SetForegroundColor(color),
                Print(text)
            )?;
            y += 1;
            Ok(())
        };
        let state = if deck.paused { "Ⅱ PAUSA" } else { "▶ PLAY" };
        let elapsed = block.position.unwrap_or(deck.seconds);
        let secs = elapsed as usize;
        line(
            GOLD,
            format!(
                " ▂▅▇▃  axAudio   /   MUSICA{:>width$}",
                format!("{state}   {:02}:{:02}", secs / 60, secs % 60),
                width = w - 27
            ),
        )?;
        if let Some(duration) = deck.duration.filter(|&d| d > 0) {
            let progress = (elapsed / duration as f64).clamp(0., 1.);
            let lit = (progress * (w - 8) as f64) as usize;
            line(
                DIM,
                format!(
                    "{}●{}  {:02}:{:02}",
                    "━".repeat(lit),
                    "─".repeat(w - 8 - lit),
                    duration / 60,
                    duration % 60
                ),
            )?;
        } else {
            line(DIM, "─".repeat(w))?;
        }
        line(
            WHITE,
            format!(
                " {:02}/{:02}   {}",
                deck.index + 1,
                total,
                clean(&deck.title)
            ),
        )?;
        let name = if deck.custom {
            "personalizado"
        } else {
            &deck.names[deck.preset]
        };
        let desc = crate::dsp::presets::list_builtin_presets()
            .into_iter()
            .find(|(n, _)| *n == name)
            .map(|(_, desc)| desc)
            .unwrap_or("Configuración personalizada");
        line(
            if deck.saved.is_some() { PINK } else { GREEN },
            format!(
                " {}    {}   ·   VOL {}%   ·   {} Hz",
                if deck.saved.is_some() {
                    "A  ORIGINAL"
                } else {
                    "B  DSP"
                },
                clean(name),
                deck.volume,
                block.rate
            ),
        )?;
        line(
            DIM,
            format!(
                " {}",
                if deck.saved.is_some() {
                    "Efectos desactivados"
                } else {
                    desc
                }
            ),
        )?;
        let count = ((w - 2) / 2).min(BANDS);
        let pad = " ".repeat((w - count * 2) / 2);
        for row in (0..h).rev() {
            let mut bars = pad.clone();
            for i in 0..count {
                let level = self.levels[i * BANDS / count];
                let fraction =
                    ((level * h as f32 - row as f32) * 8.).round().clamp(0., 8.) as usize;
                bars.push([' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'][fraction]);
                bars.push(' ');
            }
            line(
                if row * 4 >= h * 3 {
                    PINK
                } else if row * 2 >= h {
                    GOLD
                } else {
                    GREEN
                },
                bars,
            )?;
        }
        line(
            DIM,
            format!("{pad}60 Hz{:>width$}", "16 kHz", width = count * 2 - 5),
        )?;
        line(GREEN, format!(" L  {}", meter(&block.left, w - 18)))?;
        line(GREEN, format!(" R  {}", meter(&block.right, w - 18)))?;
        if self.sink == "auto_null" {
            line(PINK, " ! Sin salida física · Dummy Output".into())?;
        } else {
            line(DIM, format!(" ↳ {}", self.sink))?;
        }
        line(DIM, "─".repeat(w))?;
        if let Some(edit) = &deck.editor {
            let hint = if edit.dsp {
                r#" DSP  {"timescale":{"speed":1.15}}  ·  Enter aplicar  ·  Esc volver"#
            } else {
                " Encolar título, URL o archivo  ·  Enter añadir  ·  Esc volver"
            };
            line(
                if edit.error.is_some() { PINK } else { GOLD },
                edit.error
                    .as_deref()
                    .map(clean)
                    .unwrap_or_else(|| hint.into()),
            )?;
            let visible = edit
                .text
                .chars()
                .rev()
                .take(w - 4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>();
            line(WHITE, format!(" ❯ {visible}▏"))?;
        } else {
            line(GOLD, " Espacio pausa   ← → preset   B original/DSP".into())?;
            line(
                WHITE,
                " ± vol   R repetir   N sig.   A cola   D DSP   Q salir".into(),
            )?;
        }
        queue!(out, ResetColor)?;
        out.flush()?;
        Ok(())
    }
}
