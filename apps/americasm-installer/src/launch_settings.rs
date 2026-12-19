//! Per-installation graphics and performance settings chosen in the launcher.
//!
//! The launcher's Graphics and Performance pages edit a [`LaunchSettings`] that is saved next to
//! `launcher.ini` (`<data-mp>\config\launch-settings.ini`) and turned into the host's launch
//! environment variables right before the game starts ([`LaunchSettings::apply_env`]). Every field
//! is optional: `None` means "host default", and nothing is passed for it, so a player who never
//! opens these pages launches exactly as before.
//!
//! Only options the host really reads are offered (the `LARP_*` variables VODKA's own launcher
//! passes, see `host_settings`); a setting is never shown for something the game would ignore.
//! The settings win over the host's settings mirrored from singleplayer, since they are the
//! player's explicit choice for multiplayer.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

/// File name inside `<data-mp>\config\`.
pub const FILE_NAME: &str = "launch-settings.ini";
/// A settings file is a few hundred bytes; anything larger is not one.
const MAX_BYTES: u64 = 64 * 1024;

/// The presets on the Graphics page. [`Preset::Custom`] is what any hand-made change turns into.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Preset {
    /// Nothing is overridden.
    #[default]
    HostDefaults,
    Performance,
    Balanced,
    Quality,
    Custom,
}

impl Preset {
    pub const ALL: [Self; 5] = [
        Self::HostDefaults,
        Self::Performance,
        Self::Balanced,
        Self::Quality,
        Self::Custom,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::HostDefaults => "Host defaults",
            Self::Performance => "Performance",
            Self::Balanced => "Balanced",
            Self::Quality => "Quality",
            Self::Custom => "Custom",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::HostDefaults => "host",
            Self::Performance => "performance",
            Self::Balanced => "balanced",
            Self::Quality => "quality",
            Self::Custom => "custom",
        }
    }

    fn from_key(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.key() == s)
    }
}

/// Ray tracing mode (`LARP_RT`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RayTracing {
    Hardware,
    Software,
    Off,
}

impl RayTracing {
    pub const ALL: [Self; 3] = [Self::Hardware, Self::Software, Self::Off];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Hardware => "Hardware",
            Self::Software => "Software",
            Self::Off => "Off",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Hardware => "hardware",
            Self::Software => "software",
            Self::Off => "off",
        }
    }

    fn from_key(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.key() == s)
    }
}

/// Which graphics card Windows runs the game on (Windows "Graphics settings" per app).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GpuPreference {
    /// Windows decides.
    #[default]
    Auto,
    /// The power-saving card (usually the integrated one).
    PowerSaving,
    /// The high-performance card (usually the dedicated one).
    HighPerformance,
}

impl GpuPreference {
    pub const ALL: [Self; 3] = [Self::Auto, Self::PowerSaving, Self::HighPerformance];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Automatic (Windows decides)",
            Self::PowerSaving => "Power saving",
            Self::HighPerformance => "High performance",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::PowerSaving => "power",
            Self::HighPerformance => "high",
        }
    }

    fn from_key(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.key() == s)
    }

    /// The `UserGpuPreferences` registry data Windows keeps per program (`None` removes it).
    pub const fn registry_value(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::PowerSaving => Some("GpuPreference=1;"),
            Self::HighPerformance => Some("GpuPreference=2;"),
        }
    }
}

/// Window modes documented by VODKA (`LARP_DISPLAY_MODE`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisplayMode {
    Borderless,
    Windowed,
}

impl DisplayMode {
    pub const ALL: [Self; 2] = [Self::Borderless, Self::Windowed];

    const fn key(self) -> &'static str {
        match self {
            Self::Borderless => "borderless",
            Self::Windowed => "windowed",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.key() == key)
    }
}

/// The frame-rate caps the host takes through `LARP_FRAME_RATE`.
pub const FPS_CAPS: [u32; 5] = [30, 40, 60, 120, 144];
/// Common output sizes offered next to "host default" and "match monitor".
pub const RESOLUTIONS: [&str; 7] = [
    "1280x720",
    "1600x900",
    "1920x1080",
    "2560x1080",
    "2560x1440",
    "3440x1440",
    "3840x2160",
];
/// DLSS presets the host accepts.
pub const DLSS_PRESETS: [char; 9] = ['A', 'B', 'C', 'D', 'E', 'J', 'K', 'L', 'M'];
/// Texture memory kept resident, in MB.
pub const KEPT_MIPS_MB: [u32; 4] = [512, 1024, 2048, 4096];
/// Shader build workers.
pub const SUBRENDER_WORKERS: [u32; 5] = [2, 4, 8, 12, 16];

/// What the Graphics and Performance pages edit. `None` is "host default".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LaunchSettings {
    pub preset: Preset,
    pub gpu: GpuPreference,
    /// `WxH`; `"monitor"` is the main monitor's size, filled in at launch.
    pub resolution: Option<String>,
    pub display_mode: Option<DisplayMode>,
    /// None inherits the host. An explicit setting overrides the HDR10 preference.
    pub enable_hdr: Option<bool>,
    pub fps_cap: Option<u32>,
    pub vsync: Option<bool>,
    pub ultrawide: Option<bool>,
    pub dlss_preset: Option<char>,
    pub ray_tracing: Option<RayTracing>,
    pub async_compute: Option<bool>,
    pub lazy_pipelines: Option<bool>,
    pub perf_overlay: Option<bool>,
    pub subrender_workers: Option<u32>,
    pub kept_mips_mb: Option<u32>,
}

/// The value `resolution` holds for "the main monitor's size".
pub const MATCH_MONITOR: &str = "monitor";

impl LaunchSettings {
    /// The settings a preset stands for. [`Preset::Custom`] keeps `self` as it is.
    #[must_use]
    pub fn with_preset(&self, preset: Preset) -> Self {
        let keep = Self {
            preset,
            gpu: self.gpu,
            resolution: self.resolution.clone(),
            display_mode: self.display_mode,
            enable_hdr: self.enable_hdr,
            ultrawide: self.ultrawide,
            ..Self::default()
        };
        match preset {
            Preset::HostDefaults => Self {
                preset,
                gpu: self.gpu,
                ..Self::default()
            },
            Preset::Performance => Self {
                fps_cap: Some(60),
                vsync: Some(false),
                ray_tracing: Some(RayTracing::Off),
                async_compute: Some(true),
                lazy_pipelines: Some(true),
                kept_mips_mb: Some(512),
                subrender_workers: Some(4),
                ..keep
            },
            Preset::Balanced => Self {
                fps_cap: Some(60),
                vsync: Some(false),
                ray_tracing: Some(RayTracing::Software),
                async_compute: Some(true),
                lazy_pipelines: Some(false),
                kept_mips_mb: Some(2048),
                subrender_workers: Some(8),
                ..keep
            },
            Preset::Quality => Self {
                fps_cap: Some(60),
                vsync: Some(false),
                ray_tracing: Some(RayTracing::Hardware),
                async_compute: Some(true),
                lazy_pipelines: Some(false),
                kept_mips_mb: Some(4096),
                subrender_workers: Some(8),
                ..keep
            },
            Preset::Custom => Self {
                preset,
                ..self.clone()
            },
        }
    }

    /// Marks the settings as hand-made after a single field was changed.
    pub fn touched(&mut self) {
        self.preset = Preset::Custom;
    }

    /// Whether any option is set (the launch passes something).
    pub fn overrides_anything(&self) -> bool {
        *self
            != Self {
                preset: self.preset,
                gpu: self.gpu,
                ..Self::default()
            }
    }

    /// The `LARP_*` variables these settings set. `monitor` is the main monitor's size, used for
    /// "match monitor".
    pub fn env(&self, monitor: Option<(u32, u32)>) -> Vec<(&'static str, String)> {
        let mut out: Vec<(&'static str, String)> = Vec::new();
        let on = |b: bool| if b { "1" } else { "0" }.to_owned();
        if let Some(res) = &self.resolution {
            if res == MATCH_MONITOR {
                if let Some((w, h)) = monitor {
                    out.push(("LARP_RESOLUTION", format!("{w}x{h}")));
                }
            } else if valid_resolution(res) {
                out.push(("LARP_RESOLUTION", res.clone()));
            }
        }
        if let Some(mode) = self.display_mode {
            out.push(("LARP_DISPLAY_MODE", mode.key().to_owned()));
        }
        if let Some(hdr) = self.enable_hdr {
            out.push(("LARP_HDR", if hdr { "1" } else { "off" }.to_owned()));
        }
        if let Some(fps) = self.fps_cap.filter(|f| valid_fps_cap(*f)) {
            out.push(("LARP_FRAME_RATE", fps.to_string()));
        }
        // The host's vsync is off unless asked for; "off" is its default and needs nothing.
        if self.vsync == Some(true) {
            out.push(("LARP_VSYNC", "1".to_owned()));
        }
        if let Some(v) = self.ultrawide {
            out.push(("LARP_ULTRAWIDE", on(v)));
        }
        if let Some(p) = self.dlss_preset.filter(|p| DLSS_PRESETS.contains(p)) {
            out.push(("LARP_DLSS_PRESET", p.to_string()));
        }
        if let Some(rt) = self.ray_tracing {
            out.push(("LARP_RT", rt.key().to_owned()));
        }
        if let Some(v) = self.async_compute {
            out.push(("LARP_ASYNC_COMPUTE", on(v)));
        }
        if let Some(v) = self.lazy_pipelines {
            out.push(("LARP_LAZY_PIPELINES", on(v)));
        }
        if let Some(v) = self.perf_overlay {
            out.push(("LARP_PERF_OVERLAY", on(v)));
        }
        if let Some(n) = self.subrender_workers.filter(|n| (1..=32).contains(n)) {
            out.push(("LARP_SUBRENDER_WORKERS", n.to_string()));
        }
        if let Some(mb) = self.kept_mips_mb.filter(|mb| (128..=16384).contains(mb)) {
            out.push(("LARP_KEPT_MIPS_MB", mb.to_string()));
        }
        out
    }

    /// Puts [`env`](Self::env) over `target`. A host whose variables carry another prefix than
    /// `LARP` (`env_prefix`) gets the same values under its own names too.
    pub fn apply_env(
        &self,
        target: &mut BTreeMap<String, String>,
        env_prefix: &str,
        monitor: Option<(u32, u32)>,
    ) {
        let prefix = env_prefix.trim().to_ascii_uppercase();
        let set_ci = |map: &mut BTreeMap<String, String>, key: String, val: String| {
            map.retain(|k, _| !k.eq_ignore_ascii_case(&key));
            map.insert(key, val);
        };
        if self.vsync == Some(false) {
            target.retain(|k, _| {
                !k.eq_ignore_ascii_case("LARP_VSYNC")
                    && (prefix.is_empty() || !k.eq_ignore_ascii_case(&format!("{prefix}_VSYNC")))
            });
        }
        for (name, value) in self.env(monitor) {
            if !prefix.is_empty()
                && prefix != "LARP"
                && let Some(rest) = name.strip_prefix("LARP_")
            {
                set_ci(target, format!("{prefix}_{rest}"), value.clone());
            }
            set_ci(target, name.to_owned(), value);
        }
    }

    /// The file's text.
    pub fn to_text(&self) -> String {
        let mut s = String::from("# AmericasM launch settings (edited in the launcher)\r\n");
        let mut put = |k: &str, v: Option<String>| {
            if let Some(v) = v {
                s.push_str(&format!("{k}={v}\r\n"));
            }
        };
        let b = |v: Option<bool>| v.map(|v| if v { "1" } else { "0" }.to_owned());
        put("preset", Some(self.preset.key().to_owned()));
        put("gpu", Some(self.gpu.key().to_owned()));
        put("resolution", self.resolution.clone());
        put(
            "display_mode",
            self.display_mode.map(|mode| mode.key().to_owned()),
        );
        put("hdr", b(self.enable_hdr));
        put("fps_cap", self.fps_cap.map(|v| v.to_string()));
        put("vsync", b(self.vsync));
        put("ultrawide", b(self.ultrawide));
        put("dlss_preset", self.dlss_preset.map(|c| c.to_string()));
        put("ray_tracing", self.ray_tracing.map(|r| r.key().to_owned()));
        put("async_compute", b(self.async_compute));
        put("lazy_pipelines", b(self.lazy_pipelines));
        put("perf_overlay", b(self.perf_overlay));
        put(
            "subrender_workers",
            self.subrender_workers.map(|v| v.to_string()),
        );
        put("kept_mips_mb", self.kept_mips_mb.map(|v| v.to_string()));
        s
    }

    /// Parses the file's text; anything unknown or invalid is ignored (host default).
    pub fn parse(text: &str) -> Self {
        let mut out = Self::default();
        for line in text.trim_start_matches('\u{feff}').lines() {
            let clean = line.split(['#', ';']).next().unwrap_or("").trim();
            let Some((k, v)) = clean.split_once('=') else {
                continue;
            };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase());
            let flag = || match v.as_str() {
                "1" | "true" | "on" => Some(true),
                "0" | "false" | "off" => Some(false),
                _ => None,
            };
            let num = || v.parse::<u32>().ok();
            match k.as_str() {
                "preset" => out.preset = Preset::from_key(&v).unwrap_or_default(),
                "gpu" => out.gpu = GpuPreference::from_key(&v).unwrap_or_default(),
                "resolution" if v == MATCH_MONITOR || valid_resolution(&v) => {
                    out.resolution = Some(v);
                }
                "display_mode" => out.display_mode = DisplayMode::from_key(&v),
                "hdr" => out.enable_hdr = flag(),
                "fps_cap" => {
                    out.fps_cap = (!v.is_empty()
                        && !v.starts_with('0')
                        && v.bytes().all(|b| b.is_ascii_digit()))
                    .then(num)
                    .flatten()
                    .filter(|f| valid_fps_cap(*f))
                }
                "vsync" => out.vsync = flag(),
                "ultrawide" => out.ultrawide = flag(),
                "dlss_preset" => {
                    out.dlss_preset = v
                        .chars()
                        .next()
                        .map(|c| c.to_ascii_uppercase())
                        .filter(|c| v.len() == 1 && DLSS_PRESETS.contains(c));
                }
                "ray_tracing" => out.ray_tracing = RayTracing::from_key(&v),
                "async_compute" => out.async_compute = flag(),
                "lazy_pipelines" => out.lazy_pipelines = flag(),
                "perf_overlay" => out.perf_overlay = flag(),
                "subrender_workers" => {
                    out.subrender_workers = num().filter(|n| (1..=32).contains(n))
                }
                "kept_mips_mb" => out.kept_mips_mb = num().filter(|n| (128..=16384).contains(n)),
                _ => {}
            }
        }
        if out.preset == Preset::HostDefaults && out.overrides_anything() {
            out.preset = Preset::Custom;
        }
        out
    }

    /// Reads `<config dir>\launch-settings.ini`; a missing, oversized or linked file is the defaults.
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(FILE_NAME);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return Self::default();
        };
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Self::default();
        }
        fs::read_to_string(&path).map_or_else(|_| Self::default(), |t| Self::parse(&t))
    }

    /// Writes the file, replacing the old one in one step.
    pub fn save(&self, config_dir: &Path) -> io::Result<()> {
        fs::create_dir_all(config_dir)?;
        let path = config_dir.join(FILE_NAME);
        let tmp = config_dir.join(format!("{FILE_NAME}.tmp"));
        fs::write(&tmp, self.to_text())?;
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        fs::rename(&tmp, &path)
    }
}

/// One row on the Graphics or Performance page: a title and the choices next to it (the first
/// choice of every option but the graphics card is "Host default").
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Opt {
    pub id: u8,
    pub title: &'static str,
    pub sub: &'static str,
    pub choices: Vec<String>,
    pub selected: usize,
}

/// Option ids, as [`LaunchSettings::choose`] takes them.
pub mod opt {
    pub const RESOLUTION: u8 = 0;
    pub const FPS: u8 = 1;
    pub const VSYNC: u8 = 2;
    pub const ULTRAWIDE: u8 = 3;
    pub const GPU: u8 = 4;
    pub const DLSS: u8 = 5;
    pub const RAY_TRACING: u8 = 6;
    pub const ASYNC_COMPUTE: u8 = 7;
    pub const LAZY_PIPELINES: u8 = 8;
    pub const OVERLAY: u8 = 9;
    pub const WORKERS: u8 = 10;
    pub const TEXTURE_MEMORY: u8 = 11;
    pub const DISPLAY_MODE: u8 = 12;
    pub const HDR: u8 = 13;
}

fn labels<const N: usize>(items: [&str; N]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn tri(v: Option<bool>) -> usize {
    match v {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    }
}

fn from_tri(i: usize) -> Option<bool> {
    match i {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

fn numbers(values: &[u32], unit: &str, current: Option<u32>) -> (Vec<String>, usize) {
    let mut all: Vec<u32> = values.to_vec();
    if let Some(c) = current
        && !all.contains(&c)
    {
        all.push(c);
        all.sort_unstable();
    }
    let mut choices = vec!["Host default".to_owned()];
    choices.extend(all.iter().map(|v| format!("{v}{unit}")));
    let selected = current
        .and_then(|c| all.iter().position(|v| *v == c))
        .map_or(0, |i| i + 1);
    (choices, selected)
}

impl LaunchSettings {
    /// The rows of the Graphics page.
    pub fn graphics_options(&self) -> Vec<Opt> {
        let mut res = vec!["Host default".to_owned(), "Match monitor".to_owned()];
        res.extend(RESOLUTIONS.iter().map(|r| r.replace('x', " x ")));
        let mut res_sel = 0;
        match self.resolution.as_deref() {
            None => {}
            Some(MATCH_MONITOR) => res_sel = 1,
            Some(r) => match RESOLUTIONS.iter().position(|x| *x == r) {
                Some(i) => res_sel = i + 2,
                None => {
                    res.push(r.replace('x', " x "));
                    res_sel = res.len() - 1;
                }
            },
        }
        let (fps, fps_sel) = numbers(
            &FPS_CAPS,
            " fps",
            self.fps_cap.filter(|f| valid_fps_cap(*f)),
        );
        let mut dlss = vec!["Host default".to_owned()];
        dlss.extend(DLSS_PRESETS.iter().map(char::to_string));
        let dlss_sel = self
            .dlss_preset
            .and_then(|c| DLSS_PRESETS.iter().position(|x| *x == c))
            .map_or(0, |i| i + 1);
        let mut rt = vec!["Host default".to_owned()];
        rt.extend(RayTracing::ALL.iter().map(|r| r.label().to_owned()));
        let rt_sel = self
            .ray_tracing
            .and_then(|r| RayTracing::ALL.iter().position(|x| *x == r))
            .map_or(0, |i| i + 1);
        vec![
            Opt {
                id: opt::GPU,
                title: "Graphics card",
                sub: "The card Windows runs the game on. Applies the next time the game starts.",
                choices: GpuPreference::ALL
                    .iter()
                    .map(|g| g.label().to_owned())
                    .collect(),
                selected: GpuPreference::ALL
                    .iter()
                    .position(|g| *g == self.gpu)
                    .unwrap_or(0),
            },
            Opt {
                id: opt::RESOLUTION,
                title: "Resolution",
                sub: "Size the game renders at. Match monitor uses your main monitor's size.",
                choices: res,
                selected: res_sel,
            },
            Opt {
                id: opt::DISPLAY_MODE,
                title: "Window mode",
                sub: "Borderless fills the monitor. Windowed uses a movable window.",
                choices: labels(["Host default", "Borderless fullscreen", "Windowed"]),
                selected: self
                    .display_mode
                    .and_then(|mode| DisplayMode::ALL.iter().position(|v| *v == mode))
                    .map_or(0, |i| i + 1),
            },
            Opt {
                id: opt::HDR,
                title: "HDR10",
                sub: "On requests HDR10 when Windows HDR is enabled. Host default inherits the host setting.",
                choices: labels(["Host default", "On", "Off"]),
                selected: tri(self.enable_hdr.map(|v| !v)),
            },
            Opt {
                id: opt::FPS,
                title: "Frame-rate cap",
                sub: "Frames per second the game aims for.",
                choices: fps,
                selected: fps_sel,
            },
            Opt {
                id: opt::VSYNC,
                title: "VSync",
                sub: "Waits for the display's refresh before showing a frame.",
                choices: labels(["Host default", "Off", "On"]),
                selected: tri(self.vsync),
            },
            Opt {
                id: opt::ULTRAWIDE,
                title: "Ultrawide",
                sub: "The host's patches for 21:9 and wider monitors. Set Resolution to Match monitor too.",
                choices: labels(["Host default", "Off", "On"]),
                selected: tri(self.ultrawide),
            },
            Opt {
                id: opt::RAY_TRACING,
                title: "Ray tracing",
                sub: "Hardware needs a ray-tracing card. Off is the lightest.",
                choices: rt,
                selected: rt_sel,
            },
            Opt {
                id: opt::DLSS,
                title: "DLSS preset",
                sub: "Which DLSS model the upscaler uses (NVIDIA cards).",
                choices: dlss,
                selected: dlss_sel,
            },
        ]
    }

    /// The rows of the Performance page.
    pub fn performance_options(&self) -> Vec<Opt> {
        let (workers, workers_sel) = numbers(&SUBRENDER_WORKERS, "", self.subrender_workers);
        let (mips, mips_sel) = numbers(&KEPT_MIPS_MB, " MB", self.kept_mips_mb);
        vec![
            Opt {
                id: opt::TEXTURE_MEMORY,
                title: "Texture memory",
                sub: "How much texture detail stays loaded. Lower helps cards with little video memory.",
                choices: mips,
                selected: mips_sel,
            },
            Opt {
                id: opt::WORKERS,
                title: "Shader build workers",
                sub: "Threads that build shaders while you play. More is faster on a strong CPU.",
                choices: workers,
                selected: workers_sel,
            },
            Opt {
                id: opt::LAZY_PIPELINES,
                title: "Build shaders when needed",
                sub: "Starts faster, with a short hitch the first time something new shows up.",
                choices: labels(["Host default", "Off", "On"]),
                selected: tri(self.lazy_pipelines),
            },
            Opt {
                id: opt::ASYNC_COMPUTE,
                title: "Async compute",
                sub: "Lets the card run work side by side. Turn off if you see flicker.",
                choices: labels(["Host default", "Off", "On"]),
                selected: tri(self.async_compute),
            },
            Opt {
                id: opt::OVERLAY,
                title: "Performance overlay",
                sub: "Shows frame rate and timings in the corner of the game.",
                choices: labels(["Host default", "Off", "On"]),
                selected: tri(self.perf_overlay),
            },
        ]
    }

    /// Picks `choice` (an index into the option's `choices`) for option `id`, and turns the
    /// preset into Custom (the graphics card never does: it is not part of a preset).
    pub fn choose(&mut self, id: u8, choice: usize) {
        let before = self.clone();
        match id {
            opt::GPU => {
                self.gpu = GpuPreference::ALL.get(choice).copied().unwrap_or_default();
                return;
            }
            opt::RESOLUTION => {
                let opts = self.graphics_options();
                let label = opts
                    .iter()
                    .find(|o| o.id == id)
                    .and_then(|o| o.choices.get(choice).cloned());
                self.resolution = match (choice, label) {
                    (0, _) | (_, None) => None,
                    (1, _) => Some(MATCH_MONITOR.to_owned()),
                    (_, Some(l)) => Some(l.replace(" x ", "x")),
                };
            }
            opt::DISPLAY_MODE => {
                self.display_mode = choice
                    .checked_sub(1)
                    .and_then(|i| DisplayMode::ALL.get(i))
                    .copied();
            }
            opt::HDR => self.enable_hdr = from_tri(choice).map(|v| !v),
            opt::FPS => {
                let (choices, _) =
                    numbers(&FPS_CAPS, "", self.fps_cap.filter(|f| valid_fps_cap(*f)));
                self.fps_cap = choices.get(choice).and_then(|c| c.parse().ok());
            }
            opt::VSYNC => self.vsync = from_tri(choice),
            opt::ULTRAWIDE => self.ultrawide = from_tri(choice),
            opt::DLSS => {
                self.dlss_preset = choice
                    .checked_sub(1)
                    .and_then(|i| DLSS_PRESETS.get(i))
                    .copied();
            }
            opt::RAY_TRACING => {
                self.ray_tracing = choice
                    .checked_sub(1)
                    .and_then(|i| RayTracing::ALL.get(i))
                    .copied();
            }
            opt::ASYNC_COMPUTE => self.async_compute = from_tri(choice),
            opt::LAZY_PIPELINES => self.lazy_pipelines = from_tri(choice),
            opt::OVERLAY => self.perf_overlay = from_tri(choice),
            opt::WORKERS => {
                let (choices, _) = numbers(&SUBRENDER_WORKERS, "", self.subrender_workers);
                self.subrender_workers = choices.get(choice).and_then(|c| c.parse().ok());
            }
            opt::TEXTURE_MEMORY => {
                let (choices, _) = numbers(&KEPT_MIPS_MB, "", self.kept_mips_mb);
                self.kept_mips_mb = choices.get(choice).and_then(|c| c.parse().ok());
            }
            _ => return,
        }
        if *self != before {
            self.preset = Preset::Custom;
        }
    }
}

/// Decimal frame-rate cap range accepted by the host (`1..=1000`).
pub fn valid_fps_cap(fps: u32) -> bool {
    (1..=1000).contains(&fps)
}

/// `1920x1080`: two whole numbers between 1 and 65535 without leading zeros.
pub fn valid_resolution(res: &str) -> bool {
    res.split_once('x').is_some_and(|(w, h)| {
        [w, h].iter().all(|n| {
            !n.is_empty()
                && !n.starts_with('0')
                && n.bytes().all(|b| b.is_ascii_digit())
                && n.parse::<u16>().is_ok_and(|v| v > 0)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_defaults_pass_nothing() {
        let s = LaunchSettings::default();
        assert!(s.env(Some((1920, 1080))).is_empty());
        assert!(!s.overrides_anything());
    }

    #[test]
    fn presets_set_the_performance_options_and_keep_resolution() {
        let base = LaunchSettings {
            resolution: Some("2560x1440".into()),
            gpu: GpuPreference::HighPerformance,
            ..LaunchSettings::default()
        };
        let p = base.with_preset(Preset::Performance);
        assert_eq!(p.preset, Preset::Performance);
        assert_eq!(p.resolution.as_deref(), Some("2560x1440"));
        assert_eq!(p.gpu, GpuPreference::HighPerformance);
        assert_eq!(p.ray_tracing, Some(RayTracing::Off));
        let q = p.with_preset(Preset::Quality);
        assert_eq!(q.ray_tracing, Some(RayTracing::Hardware));
        assert_eq!(q.kept_mips_mb, Some(4096));
        // Host defaults clear everything but the card.
        let h = q.with_preset(Preset::HostDefaults);
        assert_eq!(h.resolution, None);
        assert_eq!(h.ray_tracing, None);
        assert_eq!(h.gpu, GpuPreference::HighPerformance);
        // Custom keeps what is there.
        assert_eq!(q.with_preset(Preset::Custom).kept_mips_mb, Some(4096));
    }

    #[test]
    fn env_maps_each_setting_to_the_hosts_variable() {
        let s = LaunchSettings {
            resolution: Some(MATCH_MONITOR.into()),
            fps_cap: Some(40),
            vsync: Some(true),
            ultrawide: Some(true),
            dlss_preset: Some('K'),
            ray_tracing: Some(RayTracing::Off),
            async_compute: Some(false),
            lazy_pipelines: Some(true),
            perf_overlay: Some(true),
            subrender_workers: Some(4),
            kept_mips_mb: Some(1024),
            ..LaunchSettings::default()
        };
        let env: BTreeMap<_, _> = s.env(Some((3440, 1440))).into_iter().collect();
        assert_eq!(env["LARP_RESOLUTION"], "3440x1440");
        assert_eq!(env["LARP_FRAME_RATE"], "40");
        assert_eq!(env["LARP_VSYNC"], "1");
        assert_eq!(env["LARP_ULTRAWIDE"], "1");
        assert_eq!(env["LARP_DLSS_PRESET"], "K");
        assert_eq!(env["LARP_RT"], "off");
        assert_eq!(env["LARP_ASYNC_COMPUTE"], "0");
        assert_eq!(env["LARP_LAZY_PIPELINES"], "1");
        assert_eq!(env["LARP_PERF_OVERLAY"], "1");
        assert_eq!(env["LARP_SUBRENDER_WORKERS"], "4");
        assert_eq!(env["LARP_KEPT_MIPS_MB"], "1024");
        // No monitor size known: nothing is passed for "match monitor".
        assert!(!s.env(None).iter().any(|(k, _)| *k == "LARP_RESOLUTION"));
    }

    #[test]
    fn host_caps_and_explicit_hdr_off_survive_launch_and_save() {
        for (index, fps) in [(4, "120"), (5, "144")] {
            let mut s = LaunchSettings::default();
            s.choose(opt::FPS, index);
            s.choose(opt::HDR, 2);
            let env: BTreeMap<_, _> = s.env(None).into_iter().collect();
            assert_eq!(env.get("LARP_FRAME_RATE").map(String::as_str), Some(fps));
            assert_eq!(env["LARP_HDR"], "off");
            assert_eq!(LaunchSettings::parse(&s.to_text()), s);
        }
        for unsupported in ["0", "unlimited"] {
            let s = LaunchSettings::parse(&format!("fps_cap={unsupported}"));
            assert!(s.env(None).is_empty());
        }
    }

    #[test]
    fn display_mode_and_hdr_use_documented_host_overrides() {
        let mut s = LaunchSettings::default();
        s.choose(opt::DISPLAY_MODE, 2);
        s.choose(opt::HDR, 1);
        let env: BTreeMap<_, _> = s.env(None).into_iter().collect();
        assert_eq!(env["LARP_DISPLAY_MODE"], "windowed");
        assert_eq!(env["LARP_HDR"], "1");
        assert_eq!(LaunchSettings::parse(&s.to_text()), s);
        let quality = s.with_preset(Preset::Quality);
        assert_eq!(quality.display_mode, s.display_mode);
        assert_eq!(quality.enable_hdr, s.enable_hdr);
        s.choose(opt::DISPLAY_MODE, 1);
        let env: BTreeMap<_, _> = s.env(None).into_iter().collect();
        assert_eq!(env["LARP_DISPLAY_MODE"], "borderless");
        s.choose(opt::DISPLAY_MODE, 0);
        s.choose(opt::HDR, 0);
        assert!(s.env(None).is_empty());
        assert_eq!(
            LaunchSettings::parse("display_mode=exclusive\nhdr=invalid\n"),
            LaunchSettings::default()
        );
    }

    #[test]
    fn other_host_prefixes_get_their_own_names_too() {
        let s = LaunchSettings {
            fps_cap: Some(30),
            ..LaunchSettings::default()
        };
        let mut env = BTreeMap::new();
        s.apply_env(&mut env, "vodka", None);
        assert_eq!(env["LARP_FRAME_RATE"], "30");
        assert_eq!(env["VODKA_FRAME_RATE"], "30");
        let mut larp = BTreeMap::new();
        s.apply_env(&mut larp, "LARP", None);
        assert_eq!(larp.len(), 1);
    }

    #[test]
    fn text_round_trips_and_ignores_garbage() {
        let s = LaunchSettings::default()
            .with_preset(Preset::Balanced)
            .tap(|s| {
                s.resolution = Some("1920x1080".into());
                s.dlss_preset = Some('J');
                s.gpu = GpuPreference::PowerSaving;
                s.touched();
            });
        assert_eq!(LaunchSettings::parse(&s.to_text()), s);
        let bad = "fps_cap=1001\nfps_cap=0\nresolution=big\nsubrender_workers=0\ndlss_preset=ZZ\nray_tracing=maybe\nvsync=perhaps\n";
        assert_eq!(LaunchSettings::parse(bad), LaunchSettings::default());
        assert_eq!(
            LaunchSettings::parse("\u{feff}fps_cap = 60 ; cap\n").fps_cap,
            Some(60)
        );
    }

    #[test]
    fn save_and_load_use_the_config_folder() {
        let dir =
            std::env::temp_dir().join(format!("americasm_launch_settings_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(LaunchSettings::load(&dir), LaunchSettings::default());
        let s = LaunchSettings::default().with_preset(Preset::Quality);
        s.save(&dir).unwrap();
        assert_eq!(LaunchSettings::load(&dir), s);
        s.with_preset(Preset::Performance).save(&dir).unwrap();
        assert_eq!(LaunchSettings::load(&dir).preset, Preset::Performance);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpu_preference_has_the_windows_registry_data() {
        assert_eq!(GpuPreference::Auto.registry_value(), None);
        assert_eq!(
            GpuPreference::HighPerformance.registry_value(),
            Some("GpuPreference=2;")
        );
        assert_eq!(
            GpuPreference::PowerSaving.registry_value(),
            Some("GpuPreference=1;")
        );
    }

    #[test]
    fn choosing_changes_one_setting_and_marks_the_preset_custom() {
        let mut s = LaunchSettings::default().with_preset(Preset::Quality);
        let rt = s
            .graphics_options()
            .into_iter()
            .find(|o| o.id == opt::RAY_TRACING)
            .unwrap();
        assert_eq!(rt.choices[rt.selected], "Hardware");
        s.choose(opt::RAY_TRACING, 3); // Off
        assert_eq!(s.ray_tracing, Some(RayTracing::Off));
        assert_eq!(s.preset, Preset::Custom);
        s.choose(opt::RAY_TRACING, 0);
        assert_eq!(s.ray_tracing, None);
        // Picking what is already set changes nothing, not even the preset.
        let mut q = LaunchSettings::default().with_preset(Preset::Quality);
        q.choose(opt::RAY_TRACING, 1);
        assert_eq!(q.preset, Preset::Quality);
        // The card is not part of a preset.
        q.choose(opt::GPU, 2);
        assert_eq!(q.gpu, GpuPreference::HighPerformance);
        assert_eq!(q.preset, Preset::Quality);
    }

    #[test]
    fn every_option_round_trips_through_its_choices() {
        let mut s = LaunchSettings::default();
        for page in [s.graphics_options(), s.performance_options()] {
            for o in page {
                for i in 0..o.choices.len() {
                    s.choose(o.id, i);
                    let now = s
                        .graphics_options()
                        .into_iter()
                        .chain(s.performance_options())
                        .find(|x| x.id == o.id)
                        .unwrap();
                    assert_eq!(now.selected, i, "{} choice {}", o.title, o.choices[i]);
                }
            }
        }
    }

    #[test]
    fn a_resolution_outside_the_list_still_shows_and_stays_selected() {
        let s = LaunchSettings {
            resolution: Some("2048x1152".into()),
            ..LaunchSettings::default()
        };
        let o = s
            .graphics_options()
            .into_iter()
            .find(|o| o.id == opt::RESOLUTION)
            .unwrap();
        assert_eq!(o.choices[o.selected], "2048 x 1152");
    }

    #[test]
    fn custom_decimal_fps_caps_from_1_to_1000_survive_parse_ui_and_env() {
        for fps in [1u32, 75, 120, 144, 240, 1000] {
            let s = LaunchSettings::parse(&format!("fps_cap={fps}\n"));
            assert_eq!(s.fps_cap, Some(fps), "fps={fps}");
            let env: BTreeMap<_, _> = s.env(None).into_iter().collect();
            assert_eq!(env.get("LARP_FRAME_RATE").map(String::as_str), Some(fps.to_string().as_str()));
            let opt = s
                .graphics_options()
                .into_iter()
                .find(|o| o.id == opt::FPS)
                .unwrap();
            assert_eq!(opt.choices[opt.selected], format!("{fps} fps"));
            assert_eq!(LaunchSettings::parse(&s.to_text()), s);
        }
        for invalid in ["0", "00", "060", "+60", "+060", "1001", "unlimited", "-60"] {
            let s = LaunchSettings::parse(&format!("fps_cap={invalid}\n"));
            assert_eq!(s.fps_cap, None, "invalid={invalid}");
            assert!(s.env(None).is_empty(), "invalid={invalid}");
        }
    }

    #[test]
    fn explicit_vsync_off_clears_inherited_host_vsync() {
        let mut env = BTreeMap::from([
            ("LARP_VSYNC".to_owned(), "1".to_owned()),
            ("HYPERPORT_VSYNC".to_owned(), "1".to_owned()),
        ]);
        LaunchSettings {
            vsync: Some(false),
            ..LaunchSettings::default()
        }
        .apply_env(&mut env, "hyperport", None);
        assert!(!env.contains_key("LARP_VSYNC"));
        assert!(!env.contains_key("HYPERPORT_VSYNC"));

        // Host default keeps whatever the host config set.
        let mut host_env = BTreeMap::from([("LARP_VSYNC".to_owned(), "1".to_owned())]);
        LaunchSettings::default().apply_env(&mut host_env, "larp", None);
        assert_eq!(host_env.get("LARP_VSYNC").map(String::as_str), Some("1"));
    }

    #[test]
    fn leading_zero_resolution_and_host_preset_with_overrides_are_sanitized() {
        assert!(!valid_resolution("01920x01080"));
        assert!(!valid_resolution("0x1080"));
        let s = LaunchSettings::parse("preset=host\nfps_cap=144\n");
        assert_eq!(s.fps_cap, Some(144));
        assert_eq!(s.preset, Preset::Custom);
    }

    trait Tap: Sized {
        fn tap(mut self, f: impl FnOnce(&mut Self)) -> Self {
            f(&mut self);
            self
        }
    }
    impl Tap for LaunchSettings {}
}
