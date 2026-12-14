//! `omni start`: what Omnia is, what to try, and whether its models are here.
//!
//! The login screen points here. It needs no model and always prints the same
//! guide, then the state of the two models: Laya, the decision engine that
//! reads what is typed, and Gemma, the language model that writes answers and
//! plans. Each is ready, starting, downloading (with how far), downloaded but
//! stopped, or not downloaded, and each state says what to do about it.
//!
//! `omni start --brief` is the small panel the welcome message shows after
//! login (`/etc/update-motd.d/00-omnia`, from omnia-branding).

use std::path::{Path, PathBuf};

use omnia_core::config::{Config, Settings};
use omnia_core::Result;
use omnia_model::{ModelClient, PinnedModel, Tier};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where a model stands on this machine.
#[derive(Debug, Clone, PartialEq)]
pub enum Model {
    /// Its server answers.
    Ready,
    /// Downloaded, and its server is not answering.
    Stopped,
    /// Being downloaded: how much of it is here, from 0 to 100.
    Downloading(u8),
    /// Not on this machine.
    Missing,
}

/// Both models.
#[derive(Debug, Clone, PartialEq)]
pub struct Models {
    pub laya: Model,
    pub gemma: Model,
    /// The Gemma tier this machine is configured for.
    pub tier: String,
    /// First-boot setup's one line, while it has one to say.
    pub setup: Option<String>,
    /// The network, in one line (`wifi::summary`). `None` where it could not
    /// be read (no NetworkManager).
    pub network: Option<String>,
}

impl Models {
    /// Whether the line about the network says it is down.
    fn offline(&self) -> Option<&str> {
        self.network
            .as_deref()
            .filter(|n| n.starts_with("not connected") || n.starts_with("no network"))
    }
}

impl Models {
    /// Read this machine.
    pub fn here(settings: &Settings) -> Models {
        let models = omnia_core::paths::models_dir();
        let laya = state(
            crate::router::decision_client(settings).reachable(),
            settings.decisions.model_file.trim(),
            Some(&omnia_model::DECISIONS),
            &models,
        );
        let tier = settings.model.tier.clone();
        let pin = tier.parse::<Tier>().ok().and_then(omnia_model::pinned);
        let gemma = state(
            ModelClient::from_config(&settings.model).reachable(),
            settings.modeld.model_file.trim(),
            pin,
            &models,
        );
        Models {
            laya,
            gemma,
            tier,
            setup: setup_line(&omnia_core::paths::firstboot_dir()),
            network: {
                let devices = crate::wifi::devices();
                (!devices.is_empty()).then(|| crate::wifi::summary(&devices))
            },
        }
    }
}

fn state(answers: bool, named: &str, pin: Option<&PinnedModel>, dir: &Path) -> Model {
    if answers {
        return Model::Ready;
    }
    if !named.is_empty() {
        return if Path::new(named).is_file() {
            Model::Stopped
        } else {
            Model::Missing
        };
    }
    let Some(pin) = pin else {
        return Model::Missing;
    };
    if dir.join(pin.file).is_file() {
        return Model::Stopped;
    }
    let part: PathBuf = dir.join(format!("{}.part", pin.file));
    match std::fs::metadata(&part) {
        Ok(meta) if pin.size > 0 => {
            Model::Downloading((meta.len().saturating_mul(100) / pin.size).min(99) as u8)
        }
        _ => Model::Missing,
    }
}

/// First-boot setup's state, unless it is finished or was never asked for.
fn setup_line(dir: &Path) -> Option<String> {
    if dir.join("done").exists() || !dir.join("wanted").exists() {
        return None;
    }
    let line = std::fs::read_to_string(dir.join("state")).unwrap_or_default();
    let line = line.trim();
    Some(if line.is_empty() {
        "waiting to start".to_string()
    } else {
        line.to_string()
    })
}

/// What to say about Laya.
pub fn laya_says(model: &Model) -> String {
    match model {
        Model::Ready => "ready".into(),
        Model::Stopped => "downloaded, not running: sudo systemctl start omnia-decisions".into(),
        Model::Downloading(p) => format!("downloading, {p}%"),
        Model::Missing => "not downloaded: sudo omnia-modeld fetch decisions  (0.4 GB)".into(),
    }
}

/// What to say about Gemma.
pub fn gemma_says(model: &Model, tier: &str) -> String {
    match model {
        Model::Ready => format!("ready ({tier})"),
        Model::Stopped => "downloaded, not running: sudo systemctl start omnia-modeld".into(),
        Model::Downloading(p) => format!("downloading, {p}%"),
        Model::Missing => {
            let tier = tier.parse::<Tier>().unwrap_or(Tier::Orchestrator);
            let size = omnia_model::pinned(tier)
                .map(|p| p.size_gb())
                .unwrap_or_else(|| "3.3 GB".into());
            let needs = match tier {
                Tier::Desktop => "needs 16 GB of memory",
                Tier::Large => "needs a GPU that holds it",
                Tier::XLarge => "needs a large GPU, or 32 GB of memory beside one",
                _ => "needs 8 GB of memory",
            };
            format!("not downloaded: sudo omnia-modeld fetch  ({size}, {needs})")
        }
    }
}

pub fn run(brief: bool) -> Result<i32> {
    let config = Config::load(true)?;
    let models = Models::here(&config.settings);
    if brief {
        print!("{}", panel(&models, colour()));
    } else {
        print!("{}", guide(&models, colour()));
    }
    Ok(0)
}

fn colour() -> bool {
    std::env::var_os("NO_COLOR").is_none()
        && (std::io::IsTerminal::is_terminal(&std::io::stdout())
            || std::env::var_os("OMNIA_COLOUR").is_some())
}

const TEAL: &str = "\x1b[1;36m";
const DIM: &str = "\x1b[2m";
const OFF: &str = "\x1b[0m";

fn paint(text: &str, code: &str, colour: bool) -> String {
    if colour {
        format!("{code}{text}{OFF}")
    } else {
        text.to_string()
    }
}

/// The full guide.
pub fn guide(models: &Models, colour: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{}  {}\n\n",
        paint(&format!("Omnia OS {VERSION}"), TEAL, colour),
        "The intelligent OS."
    ));
    out.push_str(
        "Omnia is a conversational Linux distribution, built on Ubuntu. Type what you want at\n\
         the prompt, in plain words. Its decision engine reads it: a question is answered from\n\
         what the machine shows, an action is shown as its exact command and runs only on your\n\
         yes, and something lasting is built as a tested package you can remove. Agents are\n\
         installed and run like applications, each within the limits you give it.\n\n",
    );
    out.push_str(&paint("Try", TEAL, colour));
    out.push('\n');
    for (what, why) in [
        ("is my disk full", "a question: it looks, then answers"),
        (
            "restart the web server",
            "an action: shown, then run on a yes",
        ),
        (
            "back up my photos every night",
            "something lasting, built and tested",
        ),
        ("why", "after a command fails: what went wrong"),
        (
            "omni decide \"<text>\" --choose a,b",
            "the decision engine, for your own text",
        ),
        ("omni agent list", "agents, managed like applications"),
        ("omni", "what happened, and what needs you"),
    ] {
        out.push_str(&format!("  {what:<36}{}\n", paint(why, DIM, colour)));
    }
    out.push('\n');
    out.push_str(&paint("Models", TEAL, colour));
    out.push('\n');
    out.push_str(&format!(
        "  Laya, the decision engine            {}\n",
        laya_says(&models.laya)
    ));
    out.push_str(&format!(
        "  Gemma, for answers and plans         {}\n",
        gemma_says(&models.gemma, &models.tier)
    ));
    if let Some(setup) = &models.setup {
        out.push_str(&format!("  First-boot setup                     {setup}\n"));
    }
    if let Some(network) = &models.network {
        out.push_str(&format!(
            "  Network                              {network}\n"
        ));
    }
    out.push_str(&format!(
        "\n{}\n",
        paint(
            "More: omni help · man omni · https://github.com/Sabk0926/Omnia-os",
            DIM,
            colour
        )
    ));
    out
}

/// The welcome panel shown after login.
pub fn panel(models: &Models, colour: bool) -> String {
    let short = |m: &Model| match m {
        Model::Ready => "ready".to_string(),
        Model::Stopped => "stopped".to_string(),
        Model::Downloading(p) => format!("downloading {p}%"),
        Model::Missing => "not downloaded".to_string(),
    };
    let mut lines = vec![
        (format!("Welcome to Omnia OS {VERSION}"), true),
        (
            "Type what you want, or start with:  omni start".to_string(),
            false,
        ),
        (
            format!(
                "Laya {} · Gemma {}",
                short(&models.laya),
                short(&models.gemma)
            ),
            false,
        ),
    ];
    if let Some(setup) = &models.setup {
        lines.push((format!("First-boot setup: {setup}"), false));
    }
    if let Some(offline) = models.offline() {
        // First-boot setup and updates need it, so say so where it is seen.
        lines.push((format!("Network: {offline}"), false));
    }
    let width = lines
        .iter()
        .map(|(l, _)| l.chars().count())
        .max()
        .unwrap_or(0)
        + 2;
    let bar = "─".repeat(width + 2);
    let mut out = format!("{}\n", paint(&format!("┌{bar}┐"), DIM, colour));
    for (line, title) in &lines {
        let pad = " ".repeat(width - line.chars().count());
        let text = if *title {
            paint(line, TEAL, colour)
        } else {
            line.clone()
        };
        out.push_str(&format!(
            "{}  {text}{pad}{}\n",
            paint("│", DIM, colour),
            paint("│", DIM, colour)
        ));
    }
    out.push_str(&format!("{}\n", paint(&format!("└{bar}┘"), DIM, colour)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omni-start-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn each_state_is_read_from_the_machine() {
        let dir = scratch("states");
        let pin = &omnia_model::DECISIONS;
        assert_eq!(state(true, "", Some(pin), &dir), Model::Ready);
        assert_eq!(state(false, "", Some(pin), &dir), Model::Missing);
        std::fs::write(dir.join(format!("{}.part", pin.file)), vec![0u8; 4096]).unwrap();
        assert_eq!(state(false, "", Some(pin), &dir), Model::Downloading(0));
        std::fs::write(dir.join(pin.file), b"gguf").unwrap();
        assert_eq!(state(false, "", Some(pin), &dir), Model::Stopped);
        // A named file is what counts, pinned or not.
        assert_eq!(
            state(false, "/nonexistent.gguf", Some(pin), &dir),
            Model::Missing
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_is_shown_only_while_it_was_asked_for_and_is_not_done() {
        let dir = scratch("setup");
        assert_eq!(setup_line(&dir), None, "never asked for");
        std::fs::write(dir.join("wanted"), "models\n").unwrap();
        assert_eq!(setup_line(&dir).as_deref(), Some("waiting to start"));
        std::fs::write(dir.join("state"), "downloading Laya\n").unwrap();
        assert_eq!(setup_line(&dir).as_deref(), Some("downloading Laya"));
        std::fs::write(dir.join("done"), "").unwrap();
        assert_eq!(setup_line(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_state_says_what_to_do() {
        assert!(laya_says(&Model::Missing).contains("sudo omnia-modeld fetch decisions"));
        assert!(laya_says(&Model::Stopped).contains("systemctl start omnia-decisions"));
        assert!(gemma_says(&Model::Missing, "orchestrator").contains("3.3 GB"));
        assert!(gemma_says(&Model::Missing, "desktop").contains("5.2 GB"));
        assert!(gemma_says(&Model::Missing, "large").contains("7.0 GB, needs a GPU"));
        assert!(gemma_says(&Model::Missing, "xlarge").contains("14.4 GB"));
        assert_eq!(
            gemma_says(&Model::Downloading(42), "desktop"),
            "downloading, 42%"
        );
    }

    #[test]
    fn the_panel_is_a_closed_frame() {
        let models = Models {
            laya: Model::Ready,
            gemma: Model::Downloading(42),
            tier: "orchestrator".into(),
            setup: Some("downloading Gemma".into()),
            network: Some("wired (enp3s0)".into()),
        };
        let panel = panel(&models, false);
        let lines: Vec<&str> = panel.lines().collect();
        assert!(lines[0].starts_with('┌') && lines.last().unwrap().starts_with('└'));
        let width = lines[0].chars().count();
        assert!(lines.iter().all(|l| l.chars().count() == width), "{panel}");
        assert!(panel.contains("Laya ready · Gemma downloading 42%"));
        assert!(panel.contains("omni start"));
        assert!(guide(&models, false).contains("First-boot setup"));
        assert!(guide(&models, false).contains("Network                              wired"));
        assert!(!panel.contains("Network"), "connected: nothing to say");
        let offline = Models {
            network: Some(crate::wifi::summary(&[crate::wifi::Device {
                name: "wlp2s0".into(),
                kind: "wifi".into(),
                state: "disconnected".into(),
                connection: String::new(),
            }])),
            ..models
        };
        let shown = super::panel(&offline, false);
        assert!(shown.contains("Network: not connected"), "{shown}");
        let lines: Vec<&str> = shown.lines().collect();
        let width = lines[0].chars().count();
        assert!(lines.iter().all(|l| l.chars().count() == width), "{shown}");
    }
}
