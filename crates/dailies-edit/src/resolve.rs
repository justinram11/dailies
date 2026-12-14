//! DaVinci Resolve bridge (P11-T3): hand a sequence to Resolve through its scripting API.
//!
//! The work happens in `resolve_bridge.py`, run by Resolve's own interpreter
//! (`ResolvePython`, 21.1+), else `[edit] resolve_python`, else `python` with
//! `RESOLVE_SCRIPT_API` / `RESOLVE_SCRIPT_LIB` set as Blackmagic's README describes. It
//! gets a JSON plan (project and timeline names, rate, size, drop frame, every original
//! with its LUT, every item with exact source/record frames, markers) and creates a **new**
//! project; it refuses a name that already exists and never opens or changes another one.
//!
//! External scripting needs DaVinci Resolve **Studio** with Preferences → System → General
//! → External scripting set to Local; Dailies never changes that. When the bridge can't
//! reach Resolve the hand-off falls back to an FCPXML export the user imports with
//! File → Import → Timeline (the result says so).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use crate::editor::{Editor, ExportRequest, Format, summary_detail};
use crate::timeline::{Timeline, TimelineOptions};

pub const SCRIPT: &str = include_str!("resolve_bridge.py");

/// How colour is handled per clip in Resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorMode {
    /// The DJI `.cube` on node 1 of each D-Log / D-Log2 clip (Resolve's default YRGB
    /// project): matches what the app shows.
    Lut,
    /// A colour-managed project (DaVinci YRGB Color Managed) with each clip's Input Color
    /// Space set (`DJI D-Log`, …), for users who grade in a wide gamut.
    Cst,
    /// Leave the clips as shot.
    None,
}

impl ColorMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lut" => Some(Self::Lut),
            "cst" | "color_managed" | "rcm" => Some(Self::Cst),
            "none" | "off" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolveRequest {
    pub sequence_id: i64,
    /// New project name; default `Dailies - <sequence title> - <timestamp>`.
    pub project_name: Option<String>,
    pub color: ColorMode,
    /// Test only: close and delete the project after checking it.
    pub cleanup: bool,
}

/// Resolve's Input Color Space name for a profile (colour-managed projects).
pub fn input_color_space(profile: &str) -> Option<&'static str> {
    match profile {
        "dlog" => Some("DJI D-Log"),
        "dlog2" => Some("DJI D-Log2"),
        "hlg" => Some("Rec.2100 HLG"),
        "rec709" => Some("Rec.709 Gamma 2.4"),
        _ => None,
    }
}

fn marker_color(kind: &str, notable: bool) -> &'static str {
    if notable {
        "Red"
    } else if kind == "speech" {
        "Blue"
    } else {
        "Green"
    }
}

/// The JSON plan the Python bridge executes.
pub fn plan(
    t: &Timeline,
    luts: &std::collections::BTreeMap<String, PathBuf>,
    project: &str,
    color: ColorMode,
    fcpxml: Option<&Path>,
    cleanup: bool,
) -> Value {
    let clips: Vec<Value> = t
        .clips
        .iter()
        .map(|c| {
            json!({
                "clip_id": c.clip_id,
                "path": c.path,
                "has_audio": c.has_audio,
                "profile": c.profile,
                "lut": if c.is_log() { luts.get(&c.profile).cloned() } else { None },
                "input_color_space": input_color_space(&c.profile),
            })
        })
        .collect();
    let mut markers = Vec::new();
    let items: Vec<Value> = t
        .items
        .iter()
        .map(|it| {
            for m in &it.markers {
                markers.push(json!({
                    "frame": it.rec_in + m.at,
                    "color": marker_color(m.kind, m.notable),
                    "name": crate::fcpxml::truncate(&m.text, 60),
                    "note": m.text,
                    "duration": m.len,
                    "custom": format!("dailies:{}:{}", m.kind, t.clip(it).clip_id),
                }));
            }
            json!({
                "clip": it.clip,
                "src_in": it.src_in,
                "src_out": it.src_out,
                "record_frame": t.start_frame + it.rec_in,
            })
        })
        .collect();
    // Two markers on one frame: Resolve keeps one; nudge later ones forward.
    let mut used = std::collections::BTreeSet::new();
    for m in &mut markers {
        let mut f = m["frame"].as_i64().unwrap_or(0);
        while !used.insert(f) {
            f += 1;
        }
        m["frame"] = json!(f);
    }
    json!({
        "project_name": project,
        "timeline_name": t.title,
        "fps": t.rate.label(),
        "width": t.width,
        "height": t.height,
        "drop_frame": t.drop,
        "start_timecode": t.tc_format().format(t.start_frame),
        "color": match color { ColorMode::Lut => "lut", ColorMode::Cst => "cst", ColorMode::None => "none" },
        "clips": clips,
        "items": items,
        "markers": markers,
        "fcpxml": fcpxml,
        "cleanup": cleanup,
    })
}

/// Interpreters to try, in order, with extra environment.
pub fn interpreters(cfg: &dailies_core::Config) -> Vec<(PathBuf, Vec<(String, String)>)> {
    let mut v = Vec::new();
    if let Some(p) = cfg.edit.resolve_python.clone().filter(|p| p.is_file()) {
        let mut env = script_env();
        if let Some(m) = &cfg.edit.resolve_modules {
            env.retain(|(k, _)| k != "PYTHONPATH");
            env.push(("PYTHONPATH".into(), m.to_string_lossy().into_owned()));
        }
        v.push((p, env));
        // An explicitly configured interpreter is the only one tried.
        return v;
    }
    #[cfg(windows)]
    {
        let pf = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| "C:\\Program Files".into());
        let rp = pf.join("Blackmagic Design/DaVinci Resolve/ResolvePython/ResolvePython.exe");
        if rp.is_file() {
            v.push((rp, Vec::new()));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let rp = PathBuf::from(
            "/Applications/DaVinci Resolve/DaVinci Resolve.app/Contents/Applications/ResolvePython",
        );
        if rp.is_file() {
            v.push((rp, Vec::new()));
        }
    }
    for name in ["python3", "python"] {
        v.push((PathBuf::from(name), script_env()));
    }
    v
}

/// `RESOLVE_SCRIPT_API` / `RESOLVE_SCRIPT_LIB` for an external Python (README defaults).
fn script_env() -> Vec<(String, String)> {
    let mut e = Vec::new();
    #[cfg(windows)]
    {
        let pd = std::env::var("PROGRAMDATA").unwrap_or_else(|_| "C:\\ProgramData".into());
        let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".into());
        let api =
            format!("{pd}\\Blackmagic Design\\DaVinci Resolve\\Support\\Developer\\Scripting");
        e.push(("PYTHONPATH".into(), format!("{api}\\Modules")));
        e.push(("RESOLVE_SCRIPT_API".into(), api));
        e.push((
            "RESOLVE_SCRIPT_LIB".into(),
            format!("{pf}\\Blackmagic Design\\DaVinci Resolve\\fusionscript.dll"),
        ));
    }
    #[cfg(target_os = "macos")]
    {
        let api =
            "/Library/Application Support/Blackmagic Design/DaVinci Resolve/Developer/Scripting";
        e.push(("PYTHONPATH".into(), format!("{api}/Modules")));
        e.push(("RESOLVE_SCRIPT_API".into(), api.into()));
        e.push((
            "RESOLVE_SCRIPT_LIB".into(),
            "/Applications/DaVinci Resolve/DaVinci Resolve.app/Contents/Libraries/Fusion/fusionscript.so".into(),
        ));
    }
    e
}

/// Run the bridge script with `plan` in `work`; returns its result object. `Err` only
/// when no interpreter could run it at all.
pub async fn run_script(
    interps: &[(PathBuf, Vec<(String, String)>)],
    work: &Path,
    plan: &Value,
    timeout: Duration,
) -> anyhow::Result<Value> {
    std::fs::create_dir_all(work)?;
    std::fs::write(work.join("resolve_bridge.py"), SCRIPT)?;
    std::fs::write(work.join("plan.json"), serde_json::to_vec_pretty(plan)?)?;
    let mut last = String::from("no Python interpreter found");
    for (exe, env) in interps {
        let mut cmd = tokio::process::Command::new(exe);
        // -I: isolated mode (no user site, no script-dir surprises); the module path comes
        // from PYTHONPATH only for external interpreters, which -I would drop, so use -E-free
        // `-s` there instead.
        if env.is_empty() {
            cmd.arg("-I");
        } else {
            cmd.arg("-s");
        }
        cmd.arg("resolve_bridge.py")
            .arg("plan.json")
            .current_dir(work)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        dailies_core::sidecar::no_console_window(&mut cmd);
        let r = tokio::time::timeout(timeout, cmd.output()).await;
        let o = match r {
            Err(_) => {
                last = format!("{} timed out after {timeout:?}", exe.display());
                continue;
            }
            Ok(Err(e)) => {
                last = format!("{}: {e}", exe.display());
                continue;
            }
            Ok(Ok(o)) => o,
        };
        let stdout = String::from_utf8_lossy(&o.stdout);
        if let Some(line) = stdout
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix("DAILIES_RESULT "))
        {
            let v: Value = serde_json::from_str(line)?;
            // A module that can't be imported by this interpreter: try the next one.
            if v["error"] == "scripting_unavailable" {
                last = format!("{}: {}", exe.display(), v["detail"]);
                continue;
            }
            return Ok(v);
        }
        last = format!(
            "{} exited with {}: {}",
            exe.display(),
            o.status,
            String::from_utf8_lossy(&o.stderr)
                .lines()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .join(" | ")
        );
    }
    Ok(json!({"ok": false, "error": "scripting_unavailable", "detail": last}))
}

impl Editor {
    /// Check whether Resolve's scripting is reachable (no project is touched).
    pub async fn resolve_probe(&self) -> anyhow::Result<Value> {
        let work = self.library.tmp_dir().join(format!(
            "resolve-probe-{}",
            dailies_core::fsutil::random_token()
        ));
        let r = run_script(
            &interpreters(&self.config()),
            &work,
            &json!({"probe": true}),
            Duration::from_secs(60),
        )
        .await;
        let _ = std::fs::remove_dir_all(&work);
        r
    }

    /// Hand a sequence to Resolve (rehydrating originals first). Runs now; the output row
    /// records the result. When scripting is unavailable, the FCPXML written for the
    /// hand-off is the result (`fallback: "fcpxml"`).
    pub async fn send_to_resolve(
        &self,
        req: &ResolveRequest,
    ) -> anyhow::Result<crate::editor::Output> {
        let id = self
            .begin(
                Some(req.sequence_id),
                "resolve",
                &json!({"color": req.color}),
            )
            .await?;
        let r = self.run_resolve(req).await;
        self.finish(id, &r).await;
        self.output(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("output {id} vanished"))
    }

    /// [`Editor::send_to_resolve`] in the background; returns the output id at once.
    pub async fn start_resolve(&self, req: ResolveRequest) -> anyhow::Result<i64> {
        let id = self
            .begin(
                Some(req.sequence_id),
                "resolve",
                &json!({"color": req.color}),
            )
            .await?;
        let me = self.clone();
        tokio::spawn(async move {
            let r = me.run_resolve(&req).await;
            me.finish(id, &r).await;
        });
        Ok(id)
    }

    async fn run_resolve(&self, req: &ResolveRequest) -> anyhow::Result<(PathBuf, Value)> {
        let opts = TimelineOptions::with_markers();
        let (t, rehydrated) = self.ensure_originals(req.sequence_id, &opts).await?;
        // The FCPXML goes along as the fallback (and is the result without scripting).
        let x = self
            .export(&ExportRequest {
                sequence_id: req.sequence_id,
                format: Format::Fcpxml,
                out_dir: None,
                options: opts.clone(),
            })
            .await?;
        let fcpxml = x.path.clone().map(PathBuf::from);
        let project = req.project_name.clone().unwrap_or_else(|| {
            format!(
                "Dailies - {} - {}",
                t.title,
                chrono::Local::now().format("%Y-%m-%d %H%M%S")
            )
        });
        let luts = self.luts();
        let p = plan(
            &t,
            &luts,
            &project,
            req.color,
            fcpxml.as_deref(),
            req.cleanup,
        );
        let work = self
            .library
            .tmp_dir()
            .join(format!("resolve-{}", dailies_core::fsutil::random_token()));
        let res = run_script(
            &interpreters(&self.config()),
            &work,
            &p,
            Duration::from_secs(600),
        )
        .await;
        let _ = std::fs::remove_dir_all(&work);
        let res = res?;
        let mut detail = summary_detail(&t, "resolve", &rehydrated);
        detail["resolve"] = res.clone();
        detail["project"] = json!(project);
        detail["fcpxml"] = json!(fcpxml);
        if res["ok"] == true {
            return Ok((fcpxml.unwrap_or_default(), detail));
        }
        match res["error"].as_str() {
            Some("scripting_unavailable") | Some("not_reachable") => {
                detail["fallback"] = json!("fcpxml");
                detail["instructions"] = json!(
                    "Resolve could not be scripted (it needs DaVinci Resolve Studio running with Preferences > System > General > External scripting = Local). In Resolve: File > Import > Timeline... and pick the FCPXML."
                );
                Ok((fcpxml.unwrap_or_default(), detail))
            }
            _ => anyhow::bail!(
                "Resolve: {} {}",
                res["error"].as_str().unwrap_or("failed"),
                res["detail"].as_str().unwrap_or("")
            ),
        }
    }
}
