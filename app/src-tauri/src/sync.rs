//! Synchronisation des fichiers du modpack (mods, configs…) avec le dépôt GitHub.

use crate::config::PACK_BASE_URL;
use crate::net::{self, Job};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Manifest {
    #[serde(default)]
    pub version: String,
    pub files: Vec<ManifestFile>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ManifestFile {
    pub path: String,
    pub sha1: String,
    pub size: u64,
    #[serde(default)]
    pub url: String,
    /// Infos du mod (nom, version, description, icône, statut) lues dans le .jar
    #[serde(default, rename = "mod", skip_serializing_if = "Option::is_none")]
    pub info: Option<serde_json::Value>,
    /// Fichier d'un mod optionnel (supprimé quand le joueur le désactive)
    #[serde(default, skip)]
    pub optional: bool,
}

/// Dossiers entièrement gérés par le launcher : ce qui n'est pas dans le manifeste y est supprimé.
const STRICT_DIRS: [&str; 1] = ["mods/"];

fn safe_rel(p: &str) -> Option<PathBuf> {
    let path = Path::new(p);
    if path.components().all(|c| matches!(c, Component::Normal(_))) {
        Some(path.to_path_buf())
    } else {
        None
    }
}

fn state_path(game_dir: &Path) -> PathBuf {
    game_dir.join(".launcher-sync.json")
}

fn load_state(game_dir: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(state_path(game_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn url_for(f: &ManifestFile) -> String {
    if !f.url.is_empty() {
        return f.url.clone();
    }
    let enc: Vec<String> = f.path.split('/').map(encode_segment).collect();
    format!("{PACK_BASE_URL}{}", enc.join("/"))
}

fn encode_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Ce qu'il reste à faire : fichiers à télécharger, fichiers à supprimer, nouvel état.
pub struct Plan {
    pub jobs: Vec<Job>,
    pub remove: Vec<PathBuf>,
    pub state: Vec<(String, String)>,
}

pub fn plan(game_dir: &Path, m: &Manifest, keep: &HashSet<String>) -> Result<Plan> {
    let state = load_state(game_dir);
    let mut jobs = Vec::new();
    let mut new_state = Vec::new();
    let mut wanted: HashSet<PathBuf> = keep.iter().filter_map(|p| safe_rel(p)).map(|r| game_dir.join(r)).collect();
    for f in &m.files {
        let rel = safe_rel(&f.path).ok_or_else(|| anyhow!("Chemin refusé dans le manifeste : {}", f.path))?;
        let dest = game_dir.join(&rel);
        wanted.insert(dest.clone());
        new_state.push((f.path.clone(), f.sha1.clone()));
        let strict = STRICT_DIRS.iter().any(|d| f.path.starts_with(d));
        let job = Job { url: url_for(f), path: dest.clone(), sha1: Some(f.sha1.clone()), size: f.size };
        let known = state.get(&f.path) == Some(&f.sha1);
        let need = if !dest.exists() {
            true
        } else if strict {
            // Mod : doit être identique à celui du dépôt, sinon on le remplace.
            job.needed(!known)
        } else {
            // Config : réécrite seulement si elle a changé dans le dépôt (le joueur garde ses réglages sinon).
            !known && job.needed(true)
        };
        if need {
            jobs.push(job);
        }
    }
    let mut remove = Vec::new();
    for d in STRICT_DIRS {
        let dir = game_dir.join(d.trim_end_matches('/'));
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                let is_jar = p.extension().map(|x| x.eq_ignore_ascii_case("jar")).unwrap_or(false);
                if p.is_file() && is_jar && !wanted.contains(&p) {
                    remove.push(p);
                }
            }
        }
    }
    Ok(Plan { jobs, remove, state: new_state })
}

pub async fn fetch_manifest() -> Result<Manifest> {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    net::get_json_cached(&format!("{PACK_BASE_URL}manifest.json?t={t}"), "manifest.json").await
}

fn optional_state_path(game_dir: &Path) -> PathBuf {
    game_dir.join(".launcher-optional.json")
}

fn optional_before(game_dir: &Path) -> HashSet<String> {
    std::fs::read_to_string(optional_state_path(game_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// `keep_optional` : Modrinth n'a pas répondu, on garde les mods optionnels déjà installés tels quels.
pub async fn sync(game_dir: &Path, m: &Manifest, progress: crate::install::Progress, keep_optional: bool) -> Result<()> {
    std::fs::create_dir_all(game_dir.join("mods"))?;
    let before = optional_before(game_dir);
    let mut wanted_opt: HashSet<String> = m.files.iter().filter(|f| f.optional).map(|f| f.path.clone()).collect();
    let keep: HashSet<String> = if keep_optional { before.difference(&wanted_opt).cloned().collect() } else { HashSet::new() };
    // Supprime les fichiers optionnels installés avant et désactivés depuis.
    for p in before.iter().filter(|p| !wanted_opt.contains(*p) && !keep.contains(*p)) {
        if let Some(rel) = safe_rel(p) {
            let _ = std::fs::remove_file(game_dir.join(rel));
        }
    }
    wanted_opt.extend(keep.iter().cloned());
    std::fs::write(optional_state_path(game_dir), serde_json::to_string(&wanted_opt.iter().collect::<Vec<_>>())?)?;
    let gd = game_dir.to_path_buf();
    let mc = m.clone();
    let Plan { jobs, remove, state: new_state } = tokio::task::spawn_blocking(move || plan(&gd, &mc, &keep)).await??;
    for p in remove {
        let _ = std::fs::remove_file(p);
    }
    let p = progress.clone();
    net::download_all(jobs, false, 6, move |d, t| p(d, t)).await?;
    let map: HashMap<String, String> = new_state.into_iter().collect();
    std::fs::write(state_path(game_dir), serde_json::to_string(&map)?)?;
    Ok(())
}

/// Nombre de fichiers à mettre à jour et taille totale.
pub fn pending(game_dir: &Path, m: &Manifest) -> (usize, u64) {
    // Les mods optionnels déjà installés ne comptent pas comme « à supprimer ».
    match plan(game_dir, m, &optional_before(game_dir)) {
        Ok(p) => (p.jobs.len() + p.remove.len(), p.jobs.iter().map(|j| j.size).sum()),
        Err(_) => (0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_and_removes() {
        let dir = std::env::temp_dir().join(format!("launcher-sync-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::write(dir.join("mods/a.jar"), b"aaa").unwrap();
        std::fs::write(dir.join("mods/b.jar"), b"bbb").unwrap();
        std::fs::write(dir.join("mods/c.jar"), b"ccc").unwrap();
        let sha_a = crate::net::sha1_file(&dir.join("mods/a.jar")).unwrap();
        let m = Manifest {
            version: String::new(),
            files: vec![ManifestFile { path: "mods/a.jar".into(), sha1: sha_a, size: 3, url: String::new(), info: None, optional: false }],
        };
        let keep: HashSet<String> = ["mods/b.jar".to_string()].into();
        let p = plan(&dir, &m, &keep).unwrap();
        assert!(p.jobs.is_empty(), "a.jar est déjà bon");
        assert_eq!(p.remove, vec![dir.join("mods/c.jar")], "seul c.jar est en trop");
        assert!(plan(&dir, &Manifest { version: String::new(), files: vec![ManifestFile { path: "../x.jar".into(), sha1: String::new(), size: 0, url: String::new(), info: None, optional: false }] }, &HashSet::new()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod manifest_tests {
    /// Manifeste produit par scripts/gen_manifest.py (mod normal, nom avec espaces, .jar abîmé, config).
    const EXEMPLE: &str = r#"{
  "version": "2e57925bb2",
  "files": [
    {
      "path": "config/create-client.toml",
      "sha1": "86eda770a6060824b090dd4df091e3bd4121279c",
      "size": 3,
      "url": "https://raw.githubusercontent.com/N4ssD/Launcher/main/modpack/config/create-client.toml"
    },
    {
      "path": "mods/create-1.21.1-6.0.4.jar",
      "sha1": "31ecfa49d9e046d23a3043e288ddc4490a8537b8",
      "size": 1462,
      "url": "https://raw.githubusercontent.com/N4ssD/Launcher/main/modpack/mods/create-1.21.1-6.0.4.jar",
      "mod": {
        "id": "create",
        "name": "Create",
        "version": "6.0.4",
        "description": "Engrenages et machines",
        "authors": "",
        "icon": "https://raw.githubusercontent.com/N4ssD/Launcher/main/modpack/meta/icons/create.png",
        "status": ""
      }
    },
    {
      "path": "mods/mon mod (v2).jar",
      "sha1": "e5ce3433020b5f24ac679f19ebeb9cf7cb60d7c7",
      "size": 259,
      "url": "https://raw.githubusercontent.com/N4ssD/Launcher/main/modpack/mods/mon%20mod%20%28v2%29.jar",
      "mod": {
        "id": "",
        "name": "mon mod (v2)",
        "version": "",
        "description": "",
        "authors": "",
        "status": "updated"
      }
    },
    {
      "path": "mods/pas-un-zip.jar",
      "sha1": "76272dc4faf660733711f58c736830d27159fb55",
      "size": 4,
      "url": "https://raw.githubusercontent.com/N4ssD/Launcher/main/modpack/mods/pas-un-zip.jar",
      "mod": {
        "id": "",
        "name": "pas-un-zip",
        "version": "",
        "description": "",
        "authors": "",
        "status": ""
      }
    }
  ]
}"#;

    #[test]
    fn lit_le_manifeste_du_script() {
        let m: super::Manifest = serde_json::from_str(EXEMPLE).expect("manifest.json lisible");
        assert_eq!(m.files.len(), 4);
        assert!(m.files.iter().any(|f| f.info.as_ref().map(|i| i["name"] == "Create").unwrap_or(false)));
    }
}
