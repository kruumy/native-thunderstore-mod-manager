use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

pub type Res<T> = Result<T, String>;

const API: &str = "https://thunderstore.io/api/experimental/package";
const STATE_FILE: &str = "thunder-mm.json";
const MAX_DOWNLOAD: u64 = 1 << 30;

#[derive(Serialize, Deserialize, Clone)]
pub struct Mod {
    pub version: String,
    /// raw thunderstore dependency strings, "Namespace-Name-1.2.3"
    pub deps: Vec<String>,
    pub explicit: bool,
    #[serde(default)]
    pub description: String,
    /// path relative to BepInEx/ -> crc32; None for installs made before this was tracked
    #[serde(default)]
    pub files: Option<BTreeMap<String, u32>>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct State {
    /// keyed by "Namespace-Name"
    pub mods: BTreeMap<String, Mod>,
}

#[derive(Deserialize)]
struct PkgResp {
    latest: PkgVersion,
}

#[derive(Deserialize)]
pub struct PkgVersion {
    pub version_number: String,
    #[serde(default)]
    pub description: String,
    pub dependencies: Vec<String>,
    pub download_url: String,
}

pub fn bepinex(game: &Path) -> PathBuf {
    game.join("BepInEx")
}

impl State {
    pub fn load(game: &Path) -> Res<State> {
        let p = bepinex(game).join(STATE_FILE);
        match fs::read_to_string(&p) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| format!("{}: {e}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(format!("{}: {e}", p.display())),
        }
    }

    pub fn save(&self, game: &Path) -> Res<()> {
        let dir = bepinex(game);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // write-then-rename so a crash can't leave a truncated state file
        let tmp = dir.join(format!("{STATE_FILE}.tmp"));
        fs::write(&tmp, json).map_err(|e| e.to_string())?;
        fs::rename(&tmp, dir.join(STATE_FILE)).map_err(|e| e.to_string())
    }

    /// mod key -> installed mods that list it as a dependency
    pub fn required_by(&self) -> HashMap<String, Vec<String>> {
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        for (k, m) in &self.mods {
            for (dep, _) in m.deps.iter().filter_map(|d| parse_dep(d)) {
                let users = out.entry(dep).or_default();
                // mods iterate in order, so a dep listed twice by one mod shows up as a repeat here
                if users.last() != Some(k) {
                    users.push(k.clone());
                }
            }
        }
        out
    }
}

/// "Namespace-Name-1.2.3" -> ("Namespace-Name", "1.2.3")
pub fn parse_dep(s: &str) -> Option<(String, String)> {
    let mut it = s.splitn(3, '-');
    let (ns, name, ver) = (it.next()?, it.next()?, it.next()?);
    Some((format!("{ns}-{name}"), ver.to_string()))
}

/// BepInEx itself is the user's responsibility, so its packs are never downloaded; only their dependencies are.
pub fn is_bepinex_pack(key: &str) -> bool {
    key.rsplit('-').next().is_some_and(|n| n.starts_with("BepInExPack"))
}

fn valid_ident(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Accepts thunderstore package URLs (/c/<game>/p/<ns>/<name>/ or /package/<ns>/<name>/)
/// or a "Namespace-Name[-version]" string. Returns "Namespace-Name".
pub fn parse_link(input: &str) -> Res<String> {
    let s = input.trim();
    let (ns, name) = if s.contains('/') {
        let segs: Vec<&str> = s.split(['/', '?', '#']).filter(|x| !x.is_empty()).collect();
        let i = segs
            .iter()
            .position(|x| *x == "p" || *x == "package")
            .ok_or("unrecognized link (expected .../p/<owner>/<name>/)")?;
        let mut rest = segs[i + 1..].iter().copied().filter(|x| *x != "download");
        (rest.next().unwrap_or(""), rest.next().unwrap_or(""))
    } else {
        let mut it = s.splitn(3, '-');
        (it.next().unwrap_or(""), it.next().unwrap_or(""))
    };
    if !valid_ident(ns) || !valid_ident(name) {
        return Err(format!("could not parse a package from '{s}'"));
    }
    Ok(format!("{ns}-{name}"))
}

pub fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let p = |s: &str| s.split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    p(a).cmp(&p(b))
}

/// GET with backoff, since thunderstore answers bursts with 429
fn get(url: &str) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    let mut wait = 1;
    loop {
        match ureq::get(url).call() {
            Err(ureq::Error::StatusCode(429)) if wait <= 16 => {
                std::thread::sleep(std::time::Duration::from_secs(wait));
                wait *= 2;
            }
            r => return r,
        }
    }
}

pub fn fetch_latest(key: &str) -> Res<PkgVersion> {
    let (ns, name) = key.split_once('-').ok_or("bad package key")?;
    if !valid_ident(ns) || !valid_ident(name) {
        return Err(format!("bad package key '{key}'"));
    }
    let r: PkgResp = get(&format!("{API}/{ns}/{name}/"))
        .map_err(|e| format!("{key}: {e}"))?
        .body_mut()
        .read_json()
        .map_err(|e| format!("{key}: {e}"))?;
    Ok(r.latest)
}

/// Splits a sanitized zip entry path into (target root, path under it).
/// Mirrors the usual thunderstore layout: plugins/, patchers/, monomod/, config/, optionally under BepInEx/.
/// core/ is deliberately not special-cased: BepInEx itself is the user's to manage.
fn route(game: &Path, key: &str, parts: &[&str]) -> Option<PathBuf> {
    let parts = match parts.first() {
        Some(p) if p.eq_ignore_ascii_case("BepInEx") => &parts[1..],
        _ => parts,
    };
    let bep = bepinex(game);
    let (base, rest) = match parts.first().map(|p| p.to_ascii_lowercase()) {
        Some(p) if p == "plugins" => (bep.join("plugins").join(key), &parts[1..]),
        Some(p) if p == "patchers" => (bep.join("patchers").join(key), &parts[1..]),
        Some(p) if p == "monomod" => (bep.join("monomod").join(key), &parts[1..]),
        Some(p) if p == "config" => (bep.join("config"), &parts[1..]),
        _ => (bep.join("plugins").join(key), parts),
    };
    if rest.is_empty() {
        return None;
    }
    Some(rest.iter().fold(base, |p, s| p.join(s)))
}

const MOD_ROOTS: [&str; 3] = ["plugins", "patchers", "monomod"];

pub fn mod_dirs(game: &Path, key: &str) -> [PathBuf; 3] {
    MOD_ROOTS.map(|r| bepinex(game).join(r).join(key))
}

fn delete_files(game: &Path, key: &str) -> Res<()> {
    for d in mod_dirs(game, key) {
        if d.exists() {
            fs::remove_dir_all(&d).map_err(|e| format!("removing {}: {e}", d.display()))?;
        }
    }
    Ok(())
}

/// path relative to BepInEx/ with '/' separators, as stored in `Mod::files`
fn rel_path(bep: &Path, p: &Path) -> String {
    let r = p.strip_prefix(bep).unwrap_or(p);
    r.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// Returns the installed files (relative to BepInEx/) with their CRC32, config files excluded.
fn download_and_extract(game: &Path, key: &str, url: &str) -> Res<BTreeMap<String, u32>> {
    // the pack is still recorded (with no files) so its dependencies are kept and shown under it
    if is_bepinex_pack(key) {
        return Ok(BTreeMap::new());
    }
    let mut bytes = Vec::new();
    get(url)
        .map_err(|e| format!("download {key}: {e}"))?
        .into_body()
        .into_reader()
        .take(MAX_DOWNLOAD + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("download {key}: {e}"))?;
    if bytes.len() as u64 > MAX_DOWNLOAD {
        return Err(format!("download {key}: larger than {} MiB, refusing", MAX_DOWNLOAD >> 20));
    }
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("{key}: bad zip: {e}"))?;

    // only touch the old install once the new archive is known to be readable
    delete_files(game, key)?;
    let mut files = BTreeMap::new();
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| format!("{key}: {e}"))?;
        if f.is_dir() {
            continue;
        }
        let name = f.name().map_err(|e| format!("{key}: {e}"))?.replace('\\', "/");
        let parts: Vec<&str> = name.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
        // zip-slip guard: entries come from the internet
        if parts.iter().any(|p| *p == ".." || p.contains(':')) || name.starts_with('/') {
            return Err(format!("{key}: unsafe path in zip: {name}"));
        }
        let Some(dest) = route(game, key, &parts) else { continue };
        let is_config = dest.starts_with(bepinex(game).join("config"));
        if is_config && dest.exists() {
            continue; // never clobber user config
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = fs::File::create(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        // zip verifies the crc while reading, so a successful copy means it matches the file
        std::io::copy(&mut f, &mut out).map_err(|e| format!("{}: {e}", dest.display()))?;
        if !is_config {
            files.insert(rel_path(&bepinex(game), &dest), f.crc32());
        }
    }
    Ok(files)
}

fn file_crc(p: &Path) -> std::io::Result<u32> {
    let mut f = fs::File::open(p)?;
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finalize());
        }
        h.update(&buf[..n]);
    }
}

#[derive(Clone, Default)]
pub struct Report {
    /// mod key -> problems found
    pub broken: BTreeMap<String, Vec<String>>,
    /// entries in plugins/, patchers/ or monomod/ that no tracked mod owns
    pub untracked: Vec<String>,
}

/// HookGenPatcher regenerates MMHOOK assemblies on every game launch, so they can't be checked.
fn runtime_generated(rel: &str) -> bool {
    rel.split('/').any(|p| p.eq_ignore_ascii_case("MMHOOK") || p.to_ascii_lowercase().starts_with("mmhook_"))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        // file_type doesn't follow symlinks, so no loops
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&e.path(), out),
            Ok(_) => out.push(e.path()),
            Err(_) => {}
        }
    }
}

fn is_dll(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll"))
}

/// Checks tracked mods' recorded files are present and unmodified.
/// Of extra files only dlls are flagged (BepInEx loads them); mods may write other files at runtime.
/// With `only`, just those mods are re-checked and the rest keep their result from `prev`.
pub fn verify(game: &Path, st: &State, only: Option<&BTreeSet<String>>, prev: &Report) -> Report {
    let bep = bepinex(game);
    let recheck = |k: &String| only.is_none_or(|o| o.contains(k));
    let mut r = Report {
        broken: prev.broken.iter().filter(|(k, _)| st.mods.contains_key(*k) && !recheck(k)).map(|(k, v)| (k.clone(), v.clone())).collect(),
        untracked: Vec::new(),
    };
    // zip paths may differ in case from what a case-insensitive filesystem created
    let norm = |s: &str| if cfg!(any(windows, target_os = "macos")) { s.to_lowercase() } else { s.to_string() };
    for (key, m) in st.mods.iter().filter(|(k, _)| recheck(k)) {
        let mut issues = Vec::new();
        let empty = BTreeMap::new();
        let files = match &m.files {
            Some(f) => f,
            None => {
                issues.push("no file record (installed by an older version) - repair to create one".into());
                &empty
            }
        };
        for (rel, crc) in files.iter().filter(|(rel, _)| !runtime_generated(rel)) {
            match file_crc(&bep.join(rel)) {
                Ok(c) if c == *crc => {}
                Ok(_) => issues.push(format!("modified: {rel}")),
                Err(_) => issues.push(format!("missing: {rel}")),
            }
        }
        if m.files.is_some() {
            let known: HashSet<String> = files.keys().map(|k| norm(k)).collect();
            let mut found = Vec::new();
            for d in mod_dirs(game, key) {
                walk(&d, &mut found);
            }
            for p in found {
                let rel = rel_path(&bep, &p);
                if is_dll(&p) && !known.contains(&norm(&rel)) && !runtime_generated(&rel) {
                    issues.push(format!("extra: {rel}"));
                }
            }
        }
        if !issues.is_empty() {
            r.broken.insert(key.clone(), issues);
        }
    }
    for sub in MOD_ROOTS {
        let Ok(rd) = fs::read_dir(bep.join(sub)) else { continue };
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if !st.mods.contains_key(&n) && !runtime_generated(&n) {
                r.untracked.push(format!("{sub}/{n}"));
            }
        }
    }
    r
}

/// Reinstalls the exact recorded version of `key`, restoring its files.
pub fn repair(cx: &Ctx, st: &mut State, key: &str) -> Res<()> {
    let ver = st.mods.get(key).ok_or(format!("{key} is not installed"))?.version.clone();
    let (ns, name) = key.split_once('-').ok_or("bad package key")?;
    // state file is editable on disk, so validate before building a url from it
    if !valid_ident(ns) || !valid_ident(name) || !ver.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err(format!("bad package '{key}' {ver}"));
    }
    (cx.log)(format!("repairing {key} {ver}"));
    cx.touch(key);
    let files = download_and_extract(cx.game, key, &format!("https://thunderstore.io/package/download/{ns}/{name}/{ver}/"))?;
    if let Some(m) = st.mods.get_mut(key) {
        m.files = Some(files);
    }
    st.save(cx.game)
}

pub struct Ctx<'a> {
    pub game: &'a Path,
    pub log: &'a dyn Fn(String),
    /// mods whose files were written or deleted, so only they get re-verified
    pub touched: RefCell<BTreeSet<String>>,
}

impl Ctx<'_> {
    pub fn touch(&self, key: &str) {
        self.touched.borrow_mut().insert(key.to_string());
    }
}

fn install_pkg(cx: &Ctx, st: &mut State, key: &str, pkg: PkgVersion, explicit: bool) -> Res<()> {
    if is_bepinex_pack(key) {
        let page = format!("https://thunderstore.io/package/{}/", key.replacen('-', "/", 1));
        (cx.log)(format!("adding dependencies of {key} {} - install or update BepInEx itself from {page}", pkg.version_number));
    } else {
        (cx.log)(format!("installing {key} {}", pkg.version_number));
        cx.touch(key);
    }
    let files = Some(download_and_extract(cx.game, key, &pkg.download_url)?);
    let explicit = explicit || st.mods.get(key).is_some_and(|m| m.explicit);
    let deps = pkg.dependencies.clone();
    st.mods.insert(
        key.to_string(),
        Mod { version: pkg.version_number, deps: deps.clone(), explicit, description: pkg.description, files },
    );
    st.save(cx.game)?;
    for d in deps {
        if let Some((k, v)) = parse_dep(&d) {
            install(cx, st, &k, false, Some(&v))?;
        }
    }
    Ok(())
}

/// Installs `key` (latest version) and its dependency tree. Already-installed packages are
/// left alone unless older than `min_version`.
pub fn install(cx: &Ctx, st: &mut State, key: &str, explicit: bool, min_version: Option<&str>) -> Res<()> {
    if let Some(m) = st.mods.get_mut(key) {
        if explicit && !m.explicit {
            m.explicit = true;
            st.save(cx.game)?;
        }
        let m = &st.mods[key];
        if min_version.is_none_or(|v| version_cmp(&m.version, v).is_ge()) {
            if explicit {
                (cx.log)(format!("{key} already installed"));
            }
            return Ok(());
        }
    }
    let pkg = fetch_latest(key)?;
    install_pkg(cx, st, key, pkg, explicit)
}

/// Updates `key` if a newer version exists. Returns the latest version.
pub fn update(cx: &Ctx, st: &mut State, key: &str) -> Res<String> {
    let pkg = fetch_latest(key)?;
    let latest = pkg.version_number.clone();
    if st.mods.get(key).is_some_and(|m| version_cmp(&latest, &m.version).is_gt()) {
        install_pkg(cx, st, key, pkg, false)?;
    }
    Ok(latest)
}

/// Removes auto-installed dependencies that nothing needs anymore.
pub fn prune(cx: &Ctx, st: &mut State) -> Res<()> {
    loop {
        let needed: HashSet<String> =
            st.mods.values().flat_map(|m| m.deps.iter().filter_map(|d| parse_dep(d).map(|x| x.0))).collect();
        let orphans: Vec<String> =
            st.mods.iter().filter(|(k, m)| !m.explicit && !needed.contains(*k)).map(|(k, _)| k.clone()).collect();
        if orphans.is_empty() {
            return Ok(());
        }
        for k in orphans {
            (cx.log)(format!("removing unneeded dependency {k}"));
            cx.touch(&k);
            delete_files(cx.game, &k)?;
            st.mods.remove(&k);
            st.save(cx.game)?;
        }
    }
}

pub fn remove(cx: &Ctx, st: &mut State, key: &str) -> Res<()> {
    if let Some(users) = st.required_by().get(key) {
        return Err(format!("{key} is required by {}", users.join(", ")));
    }
    (cx.log)(format!("removing {key}"));
    cx.touch(key);
    delete_files(cx.game, key)?;
    st.mods.remove(key);
    st.save(cx.game)?;
    prune(cx, st)?;
    (cx.log)(format!("removed {key}"));
    Ok(())
}

/// Fetches latest versions for every installed mod, 4 requests at a time.
pub fn check_updates(cx: &Ctx, st: &State) -> HashMap<String, String> {
    let keys: Vec<&String> = st.mods.keys().collect();
    let mut out = HashMap::new();
    for chunk in keys.chunks(4) {
        let results: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = chunk.iter().map(|k| s.spawn(move || (k.to_string(), fetch_latest(k)))).collect();
            hs.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        for (k, r) in results {
            match r {
                Ok(p) => {
                    out.insert(k, p.version_number);
                }
                Err(e) => (cx.log)(format!("update check failed: {e}")),
            }
        }
    }
    out
}

