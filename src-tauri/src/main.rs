//! OWS Hub — backend Tauri (biblioteca local estilo launcher).
//! Comandos: carpeta de biblioteca, descarga con progreso,
//! extracción de ZIP, búsqueda del .exe real y lanzamiento.
//!
//! Flujo Wilder Gambit (automático, 1 clic):
//!   download_installer (ZIP real de itch.io vía servidor)
//!   → extract_zip (todo el contenido)
//!   → find_game_exe (detecta el .exe jugable, ignora crash-handler/stockfish)
//!   → launch_game (ejecuta sin que el usuario haga nada más)

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use tauri::{AppHandle, Emitter, Manager};

/// Banderas de cancelación por slug (v3.4.5): el botón Cancelar del Gestor
/// antes solo marcaba la tarjeta (el Rust seguía descargando en segundo
/// plano, incluso escribiendo el mismo archivo que un reintento).
fn cancel_registry() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    static REG: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Pide abortar la descarga en curso de un juego. Lo revisa el loop de
/// chunks: corta, borra el parcial y devuelve error de cancelación.
#[tauri::command]
fn cancel_download(slug: String) -> Result<bool, String> {
    let slug = sanitize_slug(&slug);
    let reg = cancel_registry();
    let map = reg.lock().map_err(|e| e.to_string())?;
    if let Some(flag) = map.get(&slug) {
        flag.store(true, Ordering::SeqCst);
        Ok(true)
    } else {
        Ok(false)
    }
}

/// %APPDATA%/OWS/library — raíz de juegos instalados.
fn library_root(app: &AppHandle) -> Result<PathBuf, String> {
    let base = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(base.join("OWS").join("library"))
}

#[tauri::command]
async fn get_library_dir(app: AppHandle) -> Result<String, String> {
    let dir = library_root(&app)?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.to_string_lossy().to_string())
}

fn sanitize_slug(raw: &str) -> String {
    let clean: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let clean = clean.trim_matches('-').to_string();
    if clean.is_empty() {
        "game".to_string()
    } else {
        clean
    }
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("installer.zip")
        .trim();
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let clean = clean.trim().trim_matches('.').to_string();
    if clean.is_empty() {
        "installer.zip".to_string()
    } else {
        clean
    }
}

/// Extrae filename="..." de Content-Disposition (soporta filename*=UTF-8''...).
fn filename_from_content_disposition(value: Option<&reqwest::header::HeaderValue>) -> Option<String> {
    let v = value?.to_str().ok()?;
    // filename*=UTF-8''Wilder-Gambit-v0.1.0-Windows.zip
    if let Some(idx) = v.find("filename*=") {
        let rest = v[idx + "filename*=".len()..].trim().trim_matches('"').trim();
        // formato: UTF-8''nombre — nos quedamos con lo que hay tras ''
        let name = rest.split("''").last().unwrap_or(rest).trim();
        let name = name.split(';').next().unwrap_or(name).trim().trim_matches('"');
        if !name.is_empty() {
            return Some(sanitize_filename(name));
        }
    }
    if let Some(idx) = v.find("filename=") {
        let rest = v[idx + "filename=".len()..].trim();
        let rest = rest.trim_start_matches('"');
        let end = rest.find(['"', ';']).unwrap_or(rest.len());
        let name = rest[..end].trim();
        if !name.is_empty() {
            return Some(sanitize_filename(name));
        }
    }
    None
}

fn looks_like_installer_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".zip")
        || lower.ends_with(".exe")
        || lower.ends_with(".msi")
        || lower.ends_with(".apk")
        || lower.ends_with(".aab")
        || lower.ends_with(".x86_64")
}

/// Descarga el ZIP real del juego a library/<slug>/ emitiendo
/// eventos `ows-download-progress` { slug, downloaded, total }.
///
/// El endpoint del servidor (`/ows-launch-projects/:slug/download`)
/// ya resuelve itch.io vía ITCH_API_KEY y devuelve el ZIP binario
/// con `Content-Disposition: attachment; filename="*.zip"`.
/// Aquí respetamos ese filename; si la URL es genérica (`.../download`
/// sin extensión) caemos a `<slug>.zip` para que `extract_zip` funcione.
#[tauri::command]
async fn download_installer(app: AppHandle, slug: String, url: String) -> Result<String, String> {
    let slug = sanitize_slug(&slug);
    let dir = library_root(&app)?.join(&slug);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    // Timeouts anti-cuelgue (v3.4.4): sin esto, si el servidor muere a mitad
    // de la descarga (deploy de Render, hibernación), reqwest espera PARA
    // SIEMPRE y el Gestor queda en "Conectando…" al 0% eternamente.
    //   - connect: el servidor tiene 30 s para aceptar la conexión.
    //   - stall: si pasa 60 s sin llegar NI UN byte, se aborta con error
    //     claro (el Gestor lo muestra y ofrece Reintentar).
    // El total NO tiene límite: un juego de 472 MB en una conexión lenta
    // tarda igual, mientras siga llegando algo.
    const CONNECT_TIMEOUT_SECS: u64 = 30;
    const STALL_TIMEOUT_SECS: u64 = 60;
    // TTFB: el send() (espera de headers) NO lo cubre connect_timeout.
    // Sin esto, un servidor colgado antes del primer byte espera PARA
    // SIEMPRE (v3.4.5: descargas eternas en 0% con el servidor dormido).
    // 90 s es generoso (un cold start tarda <60 s); el total de la descarga
    // NO tiene límite mientras lleguen bytes (lo cubre el watchdog de abajo).
    const FIRST_BYTE_TIMEOUT_SECS: u64 = 90;
    let res = {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .build()
            .map_err(|e| format!("download client: {e}"))?;
        tokio::time::timeout(
            std::time::Duration::from_secs(FIRST_BYTE_TIMEOUT_SECS),
            client.get(&url).send(),
        )
        .await
        .map_err(|_| {
            "el servidor tarda demasiado en responder (más de 90 s sin empezar). Reintentá en unos segundos".to_string()
        })?
        .map_err(|e| {
            if e.is_connect() || e.is_timeout() {
                format!("el servidor no responde (¿actualizándose? probá en unos segundos)")
            } else {
                format!("download request: {e}")
            }
        })?
    };
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }

    let total = res.content_length().unwrap_or(0);
    let content_type = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    let disp_name = filename_from_content_disposition(
        res.headers().get(reqwest::header::CONTENT_DISPOSITION),
    );

    let url_name_raw = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .trim();
    let url_name = if looks_like_installer_file(url_name_raw) {
        Some(sanitize_filename(url_name_raw))
    } else {
        None
    };

    let mut filename = disp_name
        .clone()
        .filter(|n| looks_like_installer_file(n))
        .or(url_name)
        .or(disp_name)
        .unwrap_or_else(|| format!("{slug}.zip"));

    // Si el servidor dice que es un zip pero el nombre no tiene extensión,
    // forzamos .zip (caso `.../download` sin Content-Disposition).
    if (content_type.contains("zip") || content_type.contains("octet-stream"))
        && !filename.contains('.')
    {
        filename.push_str(".zip");
    }
    if filename.eq_ignore_ascii_case("download") || filename.eq_ignore_ascii_case("installer.bin") {
        filename = format!("{slug}.zip");
    }

    let dest = dir.join(&filename);

    let mut stream = res.bytes_stream();
    let mut file = tokio::fs::File::create(&dest)
        .await
        .map_err(|e| e.to_string())?;

    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let mut downloaded: u64 = 0;
    // Bandera fresca por intento: si había una descarga anterior del mismo
    // juego marcada como cancelada, se pisa (los intentos viejos ya
    // terminaron con error al chequear su propia bandera).
    let cancel_flag = {
        let reg = cancel_registry();
        let mut map = reg.lock().map_err(|e| e.to_string())?;
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(slug.clone(), Arc::clone(&flag));
        flag
    };
    if cancel_flag.load(Ordering::SeqCst) {
        let _ = std::fs::remove_file(&dest);
        return Err("descarga cancelada por el usuario".to_string());
    }
    loop {
        // Cancelación del Gestor: corta ya, borra el parcial.
        if cancel_flag.load(Ordering::SeqCst) {
            drop(file);
            let _ = std::fs::remove_file(&dest);
            return Err("descarga cancelada por el usuario".to_string());
        }
        // Watchdog: cada chunk tiene STALL_TIMEOUT_SECS para llegar. Si el
        // servidor se cuelga a mitad del stream, esto corta en vez de
        // quedarse en "Descargando… 0%" para siempre.
        let chunk = match tokio::time::timeout(
            std::time::Duration::from_secs(STALL_TIMEOUT_SECS),
            stream.next(),
        )
        .await
        {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(e))) => return Err(format!("download chunk: {e}")),
            Ok(None) => break,
            Err(_) => {
                drop(file);
                let _ = std::fs::remove_file(&dest);
                return Err("el servidor dejó de enviar datos a mitad de la descarga (¿se está actualizando?). Reintentá en unos segundos".to_string());
            }
        };
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        downloaded += chunk.len() as u64;
        let _ = app.emit(
            "ows-download-progress",
            serde_json::json!({ "slug": slug, "downloaded": downloaded, "total": total }),
        );
    }
    file.flush().await.map_err(|e| e.to_string())?;
    drop(file);

    // ── Validación: debe ser un ZIP real, no una página HTML de error ──
    let meta = std::fs::metadata(&dest).map_err(|e| e.to_string())?;
    if meta.len() == 0 {
        let _ = std::fs::remove_file(&dest);
        return Err("descarga vacía (0 bytes)".to_string());
    }
    let mut head = [0u8; 4];
    {
        use std::io::Read;
        let mut f = std::fs::File::open(&dest).map_err(|e| e.to_string())?;
        let n = f.read(&mut head).map_err(|e| e.to_string())?;
        if n < 4 || &head[0..2] != b"PK" {
            let _ = std::fs::remove_file(&dest);
            if content_type.contains("text/html") || (n >= 1 && head[0] == b'<') {
                return Err(
                    "el servidor devolvió HTML en vez del ZIP (¿juego sin instalador o itch restringido?)"
                        .to_string(),
                );
            }
            return Err("el archivo descargado no es un ZIP válido".to_string());
        }
    }

    Ok(dest.to_string_lossy().to_string())
}

/// Extrae un ZIP a la carpeta destino (protegido contra zip-slip).
#[tauri::command]
fn extract_zip(zip_path: String, dest_dir: String) -> Result<String, String> {
    let file = std::fs::File::open(&zip_path)
        .map_err(|e| format!("no se pudo abrir el ZIP: {e}"))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("ZIP inválido (¿descarga incompleta?): {e}"))?;
    std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let out = match entry.enclosed_name() {
            Some(p) => PathBuf::from(&dest_dir).join(p),
            None => continue,
        };
        if entry.is_dir() {
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
        } else {
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out_file = std::fs::File::create(&out).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out_file).map_err(|e| e.to_string())?;
        }
    }
    Ok(dest_dir)
}

fn exe_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

fn is_ignored_exe(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_lowercase();
    // Crash-handler de Unity, desinstaladores y binarios internos no son el juego.
    if lower.contains("unitycrashhandler")
        || lower.contains("crashhandler")
        || lower.contains("unins")
        || lower.contains("uninstall")
    {
        return true;
    }
    // Motor de ajedrez interno de Wilder Gambit y plugins: nunca lanzar.
    if lower.contains("streamingassets") || lower.contains("stockfish") || lower.contains("monobleedingedge") {
        return true;
    }
    // Carpetas internas de Unity
    if lower.contains("_data/") || lower.contains("_data\\") {
        return true;
    }
    false
}

fn has_data_sibling(exe: &Path) -> bool {
    let stem = exe_stem(exe);
    if stem.is_empty() {
        return false;
    }
    match exe.parent() {
        Some(parent) => parent.join(format!("{stem}_Data")).is_dir(),
        None => false,
    }
}

fn exe_file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// Busca el .exe jugable dentro de la carpeta extraída.
///
/// Prioridad:
///  1. `preferred` exacto (ej. "Wilder Gambit.exe") si existe.
///  2. .exe en la raíz (sin crash-handler) con carpeta `<nombre>_Data` al lado (caso Unity).
///  3. .exe en raíz más grande (descarta uninstallers pequeños).
///  4. Búsqueda recursiva (máx. 4 niveles, salta StreamingAssets) con la misma prioridad.
#[tauri::command]
fn find_game_exe(dest_dir: String, preferred: Option<String>) -> Result<String, String> {
    let root = PathBuf::from(&dest_dir);
    if !root.is_dir() {
        return Err(format!("no existe la carpeta instalada: {dest_dir}"));
    }

    // 1) Preferido exacto
    if let Some(pref) = preferred {
        let pref = pref.trim();
        if !pref.is_empty() {
            let candidate = root.join(pref);
            if candidate.is_file() && !is_ignored_exe(&candidate) {
                return Ok(candidate.to_string_lossy().to_string());
            }
            // Intento insensible a mayúsculas en la raíz
            if let Ok(entries) = std::fs::read_dir(&root) {
                let want = pref.to_lowercase();
                for e in entries.flatten() {
                    let p = e.path();
                    if p.is_file()
                        && p.extension().map(|x| x.eq_ignore_ascii_case("exe")).unwrap_or(false)
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n.to_lowercase() == want)
                            .unwrap_or(false)
                    {
                        return Ok(p.to_string_lossy().to_string());
                    }
                }
            }
        }
    }

    // 2) y 3) .exe en la raíz
    let mut root_exes: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file()
                && p.extension().map(|x| x.eq_ignore_ascii_case("exe")).unwrap_or(false)
                && !is_ignored_exe(&p)
            {
                root_exes.push(p);
            }
        }
    }
    if root_exes.len() == 1 {
        return Ok(root_exes[0].to_string_lossy().to_string());
    }
    if !root_exes.is_empty() {
        // Prefiere el que tenga _Data al lado (build Unity real)
        let mut with_data: Vec<&PathBuf> = root_exes.iter().filter(|p| has_data_sibling(p)).collect();
        if with_data.len() == 1 {
            return Ok(with_data[0].to_string_lossy().to_string());
        }
        if !with_data.is_empty() {
            with_data.sort_by_key(|p| std::cmp::Reverse(exe_file_size(p)));
            return Ok(with_data[0].to_string_lossy().to_string());
        }
        // Sin _Data: el más grande (evita uninstallers / helpers pequeños)
        root_exes.sort_by_key(|p| std::cmp::Reverse(exe_file_size(p)));
        return Ok(root_exes[0].to_string_lossy().to_string());
    }

    // 4) Recursivo (carpetas con nombre de versión, builds anidados, etc.)
    let mut stack: Vec<(PathBuf, u8)> = vec![(root.clone(), 0)];
    let mut found: Vec<(PathBuf, u8)> = Vec::new();
    while let Some((dir, depth)) = stack.pop() {
        if depth > 4 {
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
                if name == "streamingassets"
                    || name == "__macosx"
                    || name.starts_with('.')
                    || name == "monobleedingedge"
                {
                    continue;
                }
                stack.push((p, depth + 1));
            } else if p.is_file()
                && p.extension().map(|x| x.eq_ignore_ascii_case("exe")).unwrap_or(false)
                && !is_ignored_exe(&p)
            {
                found.push((p, depth));
            }
        }
    }
    if found.is_empty() {
        return Err("no se encontró ningún .exe del juego en la carpeta extraída".to_string());
    }
    // Prefiere con _Data, luego menor profundidad, luego mayor tamaño
    found.sort_by(|a, b| {
        let da = has_data_sibling(&a.0);
        let db = has_data_sibling(&b.0);
        db.cmp(&da)
            .then(a.1.cmp(&b.1))
            .then(exe_file_size(&b.0).cmp(&exe_file_size(&a.0)))
    });
    Ok(found[0].0.to_string_lossy().to_string())
}

/// Lanza el .exe del juego (cwd = carpeta del exe, como un launcher).
#[tauri::command]
fn launch_game(exe_path: String) -> Result<(), String> {
    let exe = Path::new(&exe_path);
    if !exe.is_file() {
        return Err(format!("no existe el ejecutable: {exe_path}"));
    }
    let cwd = exe.parent().unwrap_or(Path::new("."));
    std::process::Command::new(exe)
        .current_dir(cwd)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ═══════════════════════════════════════════════════════
// OWS HUB APPS (instaladores de Windows)
//
// Bajar el instalador con el navegador deja el archivo con Mark-of-the-Web:
// en equipos con la zona de Internet restringida Windows lo bloquea con
// "No se pueden abrir estos archivos" (y además aparece SmartScreen por no
// estar firmado). Si lo descarga la propia app, el archivo no lleva esa
// marca y el instalador arranca sin esos avisos.
// ═══════════════════════════════════════════════════════

/// Carpeta propia para instaladores de OWS Hub Apps.
fn hub_apps_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("installers");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// Descarga un instalador de OWS Hub Apps y devuelve su ruta local.
#[tauri::command]
async fn download_hub_app(app: AppHandle, slug: String, url: String) -> Result<String, String> {
    let slug = sanitize_slug(&slug);
    let dir = hub_apps_dir(&app)?;

    let raw_name = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    let cleaned: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = if cleaned.is_empty() {
        "setup.exe".to_string()
    } else {
        cleaned
    };
    let dest = dir.join(format!("{slug}-{name}"));

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("download client: {e}"))?;
    let mut res = tokio::time::timeout(
        std::time::Duration::from_secs(90),
        client.get(&url).send(),
    )
    .await
    .map_err(|_| "el servidor tarda demasiado en responder".to_string())?
    .map_err(|e| format!("download request: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }

    let total = res.content_length().unwrap_or(0);
    let mut file = std::fs::File::create(&dest).map_err(|e| e.to_string())?;
    let mut downloaded: u64 = 0;
    use std::io::Write;
    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        file.write_all(&chunk).map_err(|e| e.to_string())?;
        downloaded += chunk.len() as u64;
        let _ = app.emit(
            "ows-hub-app-progress",
            serde_json::json!({ "slug": slug, "downloaded": downloaded, "total": total }),
        );
    }
    file.flush().map_err(|e| e.to_string())?;
    drop(file);

    if downloaded == 0 {
        let _ = std::fs::remove_file(&dest);
        return Err("descarga vacía (0 bytes)".to_string());
    }

    Ok(dest.to_string_lossy().to_string())
}

/// Ejecuta el instalador descargado (solo dentro de la carpeta de instaladores).
#[tauri::command]
fn run_hub_app_installer(app: AppHandle, path: String) -> Result<(), String> {
    let base = hub_apps_dir(&app)?
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let target = Path::new(&path)
        .canonicalize()
        .map_err(|e| format!("no existe el instalador: {e}"))?;
    if !target.starts_with(&base) {
        return Err("instalador fuera de la carpeta de descargas".to_string());
    }
    std::process::Command::new(&target)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Carpeta propia para que el updater de Tauri extraiga el instalador del Hub.
///
/// El plugin extrae en `std::env::temp_dir()`. Si TEMP apunta a una carpeta
/// con etiqueta de integridad baja (por ejemplo un TEMP redirigido dentro de
/// `%LOCALAPPDATA%\Temp`), el instalador hereda ese nivel y Windows no lo deja
/// reemplazar los archivos de `%LOCALAPPDATA%\OWS Hub` ("Error opening file
/// for writing"). Antes de instalar fijamos TEMP/TMP a una carpeta bajo los
/// datos de la app, creada por el Hub con integridad media.
#[tauri::command]
fn prepare_hub_update(app: AppHandle) -> Result<String, String> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())?
        .join("updater-tmp");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("no se pudo preparar la carpeta de actualización: {e}"))?;
    std::env::set_var("TEMP", &dir);
    std::env::set_var("TMP", &dir);
    Ok(dir.to_string_lossy().to_string())
}

// ═══════════════════════════════════════════════════════
// DESINSTALAR
//
// Borrar desde el frontend es la operación más peligrosa del Hub: `dir` viene
// del WebView y podría ser cualquier ruta del disco. Por eso solo se acepta
// una carpeta que sea HIJA DIRECTA de una raíz de biblioteca conocida (la
// por defecto %APPDATA%/OWS/library o la personalizada en el setup), nunca la
// raíz ni una carpeta fuera, y nunca a través de un enlace simbólico.
// ═══════════════════════════════════════════════════════

/// Tamaño total en disco de una carpeta (bytes). No sigue enlaces simbólicos.
fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(ft) if ft.is_symlink() => continue, // nunca atravesar un link
                Ok(ft) if ft.is_dir() => stack.push(p),
                Ok(_) => {
                    if let Ok(m) = e.metadata() {
                        total += m.len();
                    }
                }
                Err(_) => continue,
            }
        }
    }
    total
}

/// Resuelve la ruta real (absoluta, con symlinks resueltos) para comparar.
fn real_path(p: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(p).map_err(|e| format!("no se pudo resolver {}: {e}", p.display()))
}

/// Valida `target` contra la lista de raíces ya canonicalizadas.
/// Solo acepta hijas directas (una carpeta = un juego).
fn resolve_game_dir(target: &Path, roots: &[PathBuf]) -> Result<PathBuf, String> {
    for root in roots {
        if target.parent() != Some(root.as_path()) {
            continue;
        }
        if !target.starts_with(root) {
            continue;
        }
        if !target.is_dir() {
            return Err("esa carpeta de juego ya no existe".to_string());
        }
        return Ok(target.to_path_buf());
    }

    let mut permitidas: Vec<String> = roots.iter().map(|r| r.to_string_lossy().to_string()).collect();
    permitidas.dedup();
    Err(format!(
        "La carpeta '{}' no esta dentro de una biblioteca del Hub (bibliotecas: {}).",
        target.display(),
        permitidas.join(" | ")
    ))
}

/// Devuelve la carpeta a borrar solo si es una carpeta de juego legítima.
/// `library_bases` son las carpetas que el frontend declara como biblioteca
/// (la personalizada del setup y/o la detectada); todas se tratan igual.
fn safe_game_dir(
    app: &AppHandle,
    dir: &str,
    library_bases: Option<&[String]>,
) -> Result<PathBuf, String> {
    let raw = dir.trim();
    if raw.is_empty() {
        return Err("no se indico que juego desinstalar".to_string());
    }
    let target = real_path(Path::new(raw))?;

    let mut roots: Vec<PathBuf> = Vec::new();
    let default_root = library_root(app)?;
    if default_root.exists() {
        roots.push(real_path(&default_root)?);
    }
    for base in library_bases.unwrap_or(&[]) {
        let b = PathBuf::from(base.trim());
        if b.is_dir() {
            roots.push(real_path(&b)?);
        }
    }
    // Dedup por ruta canonica (la detectada y la guardada suelen coincidir).
    let mut uniq: Vec<PathBuf> = Vec::new();
    for r in roots {
        if !uniq.contains(&r) {
            uniq.push(r);
        }
    }
    if uniq.is_empty() {
        return Err("no se pudo resolver la biblioteca de juegos del Hub".to_string());
    }

    resolve_game_dir(&target, &uniq)
}

/// Tamaño en disco de la carpeta de un juego (bytes). 0 si no existe.
#[tauri::command]
fn game_dir_size(dir: String) -> Result<u64, String> {
    let p = PathBuf::from(dir.trim());
    if !p.is_dir() {
        return Ok(0);
    }
    Ok(dir_size(&p))
}

/// Quita el atributo "solo lectura" de todo el árbol.
///
/// OJO: en Windows `std::fs::Permissions::set_readonly()` SOLO cambia el valor
/// en memoria (modifica un bit de un struct y no llama al sistema), así que no
/// sirve para nada aquí. Hay que hablar con Windows de verdad: `attrib` forma
/// parte del sistema y quita el atributo recursivamente.
fn clear_readonly(path: &Path) {
    let target = path.display().to_string();
    // El directorio y todo lo que hay debajo, archivos y carpetas.
    let _ = std::process::Command::new("attrib")
        .arg("-R")
        .arg(&target)
        .arg("/S")
        .arg("/D")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    // `attrib` con comodín cubre el contenido; esto cubre la propia raíz.
    let _ = std::process::Command::new("attrib")
        .arg("-R")
        .arg(format!("{target}\\*"))
        .arg("/S")
        .arg("/D")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// ¿Hay un .exe de esta carpeta en ejecución?
///
/// Truco sin dependencias: un ejecutable cargado por Windows no se puede abrir
/// para escritura. Un archivo solo lectura también falla, así que se descarta
/// ese caso para no dar falsos positivos.
fn is_game_running(dir: &Path) -> bool {
    let mut stack = vec![(dir.to_path_buf(), 0u8)];
    let mut checked = 0usize;
    while let Some((d, depth)) = stack.pop() {
        if depth > 2 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(ft) if ft.is_symlink() => continue,
                Ok(ft) if ft.is_dir() => stack.push((p, depth + 1)),
                Ok(_) => {
                    let is_exe = p
                        .extension()
                        .map(|x| x.eq_ignore_ascii_case("exe"))
                        .unwrap_or(false);
                    if !is_exe {
                        continue;
                    }
                    checked += 1;
                    if checked > 40 {
                        return false; // no escanear un árbol enorme
                    }
                    let Ok(meta) = std::fs::metadata(&p) else { continue };
                    if meta.permissions().readonly() {
                        continue;
                    }
                    if std::fs::OpenOptions::new().write(true).open(&p).is_err() {
                        return true;
                    }
                }
                Err(_) => continue,
            }
        }
    }
    false
}

/// Traduce el error de Windows a algo que el usuario entienda.
/// Se mira `raw_os_error()` (numero) y NO el texto: en Windows el mensaje sale
/// en el idioma del sistema ("Acceso denegado", "Access denied"...).
fn friendly_uninstall_error(e: &std::io::Error, running: bool) -> String {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    match e.raw_os_error() {
        Some(ERROR_ACCESS_DENIED) => {
            if running {
                "No se pudo borrar: el juego sigue abierto. Ciérralo (y su lanzador) y reinténtalo.".to_string()
            } else {
                "No se pudo borrar: Windows denegó el acceso. Cierra el juego y el explorador de archivos, y reinténtalo.".to_string()
            }
        }
        Some(ERROR_SHARING_VIOLATION) | Some(ERROR_LOCK_VIOLATION) => {
            "No se pudo borrar: hay un archivo del juego en uso. Cierra el juego y reinténtalo.".to_string()
        }
        _ => {
            let code = e.raw_os_error().map(|c| c.to_string()).unwrap_or_default();
            if code.is_empty() {
                format!("No se pudo borrar la carpeta del juego: {e}")
            } else {
                format!("No se pudo borrar la carpeta del juego: {e} (codigo {code})")
            }
        }
    }
}

/// Sufijo de las carpetas apartadas para borrado diferido.
const PENDING_SUFFIX: &str = ".__borrando__";

/// Al arrancar el Hub, limpia lo que quedó a medias en una desinstalación
/// anterior (el juego ya salía de la biblioteca, pero la carpeta no se pudo
/// borrar porque estaba en uso). Se ejecuta con la app cerrada, así que ya no
/// hay Handles: el borrado sí funciona.
#[tauri::command]
fn sweep_pending_removals(app: AppHandle) -> Result<usize, String> {
    let mut pending: Vec<PathBuf> = Vec::new();
    let mut roots: Vec<PathBuf> = vec![library_root(&app)?];

    for root in roots.iter_mut() {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(PENDING_SUFFIX) {
                pending.push(e.path());
            }
        }
    }

    let mut done = 0usize;
    for p in pending {
        clear_readonly(&p);
        if std::fs::remove_dir_all(&p).is_ok() {
            done += 1;
        }
    }
    Ok(done)
}

/// Borra la carpeta de un juego instalado y devuelve lo que quedó libre.
///
/// Borrado en dos fases porque en Windows un archivo abierto (el juego en
/// marcha, un antivirus, el explorador) bloquea `remove_dir_all` con
/// ERROR_ACCESS_DENIED y el juego queda "a medias":
///   1) reintentos con `clear_readonly` + espera.
///   2) si no se puede, se aparta la carpeta a `<slug>.__borrando__`; así el
///      juego desaparece de la biblioteca al instante y `sweep_pending_removals`
///      la borra de verdad al siguiente arranque (con la app ya cerrada).
#[tauri::command]
async fn uninstall_game(
    app: AppHandle,
    dir: String,
    library_bases: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let target = safe_game_dir(&app, &dir, library_bases.as_deref())?;
    let bytes = dir_size(&target);
    let name = target
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    let _ = app.emit(
        "ows-uninstall-progress",
        serde_json::json!({ "phase": "removing", "dir": target.to_string_lossy(), "bytes": bytes }),
    );

    let to_remove = target.clone();
    let outcome: Result<(bool, String), String> =
        tauri::async_runtime::spawn_blocking(move || {
            // Los ZIP de juego traen archivos en solo lectura y otros procesos
            // pueden tenerlos abiertos: se limpia el atributo antes de intentar.
            clear_readonly(&to_remove);
            let mut last: Option<std::io::Error> = None;

            for attempt in 0..5u64 {
                match std::fs::remove_dir_all(&to_remove) {
                    Ok(()) => return Ok((true, String::new())),
                    Err(e) => {
                        last = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(250 * (attempt + 1)));
                        clear_readonly(&to_remove);
                    }
                }
            }

            // Fase 2: apartar la carpeta. Es un rename, que Windows suele
            // permitir aunque el contenido esté en uso.
            let parked = PathBuf::from(format!(
                "{}{}",
                to_remove.to_string_lossy(),
                PENDING_SUFFIX
            ));
            if std::fs::rename(&to_remove, &parked).is_ok() {
                return Ok((false, parked.to_string_lossy().to_string()));
            }

            // Ni borrar ni renombrar: hay un bloqueo real.
            let err = last.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::Other, "borrado fallido")
            });
            Err(friendly_uninstall_error(&err, is_game_running(&to_remove)))
        })
        .await
        .map_err(|e| e.to_string())?;

    let (borrado, pendiente) = outcome?;
    let _ = app.emit(
        "ows-uninstall-progress",
        serde_json::json!({ "phase": "done", "dir": name }),
    );
    Ok(serde_json::json!({
        "dir": name,
        "bytes": bytes,
        "deleted": borrado,
        "pending": pendiente,
    }))
}

// ══════════════════════════════════════════════════════════════
// ACTUALIZACIÓN DELTA — baja solo los archivos que cambiaron
// ──────────────────────────────────────────────────────────────
// El servidor expone el manifiesto del ZIP oficial (path + tamaño +
// CRC32 por archivo) y sirve cada entrada por separado:
//   1) se comparan los archivos locales contra el manifiesto,
//   2) se descargan solo los nuevos o modificados (verificados por
//      tamaño y CRC32 antes de reemplazarlos),
//   3) se eliminan los archivos que ya no están en el manifiesto.
// Ante cualquier fallo, el frontend cae al ZIP completo de siempre.
// ══════════════════════════════════════════════════════════════

const DELTA_CONNECT_TIMEOUT_SECS: u64 = 30;
const DELTA_FIRST_BYTE_TIMEOUT_SECS: u64 = 90;
const DELTA_STALL_TIMEOUT_SECS: u64 = 60;

const DELTA_CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            if c & 1 != 0 {
                c = 0xEDB8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn delta_crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        let idx = ((crc ^ b as u32) & 0xFF) as usize;
        crc = DELTA_CRC32_TABLE[idx] ^ (crc >> 8);
    }
    crc
}

fn delta_crc32_file(path: &Path, cancel: &AtomicBool) -> Result<u32, String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    let mut buf = [0u8; 64 * 1024];
    let mut crc = 0xFFFF_FFFFu32;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("descarga cancelada por el usuario".to_string());
        }
        let n = file.read(&mut buf).map_err(|e| format!("leyendo {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        crc = delta_crc32_update(crc, &buf[..n]);
    }
    Ok(!crc)
}

fn sanitize_delta_rel_path(raw: &str) -> Option<String> {
    let s = raw.trim().replace('\\', "/");
    if s.is_empty() || s.starts_with('/') || s.ends_with('/') || s.contains(':') || s.contains('\0') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in s.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn delta_target_path(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for seg in rel.split('/') {
        p.push(seg);
    }
    p
}

fn delta_collect_local(root: &Path) -> Result<HashMap<String, (String, PathBuf)>, String> {
    let mut out: HashMap<String, (String, PathBuf)> = HashMap::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| format!("no se pudo leer {}: {e}", dir.display()))?;
        for ent in entries.flatten() {
            let ft = match ent.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                continue;
            }
            let p = ent.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                if let Ok(rel) = p.strip_prefix(root) {
                    let parts: Vec<String> = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .collect();
                    if !parts.is_empty() {
                        let rel_str = parts.join("/");
                        out.insert(rel_str.to_lowercase(), (rel_str, p));
                    }
                }
            }
        }
    }
    Ok(out)
}

fn delta_percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn delta_prune_empty_dirs(dir: &Path, is_root: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else { return; };
    let paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    for p in paths {
        if p.is_dir() {
            let is_link = std::fs::symlink_metadata(&p)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true);
            if !is_link {
                delta_prune_empty_dirs(&p, false);
            }
        }
    }
    if !is_root {
        if let Ok(mut rd) = std::fs::read_dir(dir) {
            if rd.next().is_none() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
}

const DELTA_SYNC_VERSION: u32 = 1;
const DELTA_SYNC_MIN_FILE_SIZE: u64 = 8 * 1024 * 1024;
const DELTA_SYNC_MAX_BODY_BYTES: usize = 950_000;
const DELTA_CDC_MIN: usize = 8 * 1024;
const DELTA_CDC_MAX: usize = 256 * 1024;
const DELTA_CDC_MASK: u32 = 0xFFFF;
const DELTA_CANCELLED_MSG: &str = "descarga cancelada por el usuario";
const DELTA_CDC_GEAR: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut x: u32 = 0x1234_5678;
    let mut i = 0usize;
    while i < 256 {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        table[i] = x;
        i += 1;
    }
    table
};

#[derive(Clone)]
struct DeltaEntry {
    rel: String,
    size: u64,
    crc32: u32,
    csize: Option<u64>,
    method: Option<u16>,
}

struct DeltaTask {
    rel: String,
    size: u64,
    crc32: u32,
    csize: Option<u64>,
    use_raw: bool,
    sync_from: Option<PathBuf>,
}

struct DeltaSyncPlan {
    chunks: Vec<(u64, u32)>,
    hashes: Vec<String>,
}

fn delta_chunk_hash_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(data);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for &b in &digest[..16] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn delta_sync_url_from_file_base(file_base_url: &str) -> Option<String> {
    file_base_url
        .trim_end_matches('/')
        .strip_suffix("/file")
        .map(|base| format!("{base}/sync"))
}

fn delta_collect_local_chunks(path: &Path, cancel: &AtomicBool) -> Result<DeltaSyncPlan, String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    let mut read_buf = vec![0u8; 256 * 1024];
    let mut current: Vec<u8> = Vec::with_capacity(DELTA_CDC_MAX);
    let mut chunks: Vec<(u64, u32)> = Vec::new();
    let mut hashes: Vec<String> = Vec::new();
    let mut hash: u32 = 0;
    let mut chunk_len: usize = 0;
    let mut chunk_offset: u64 = 0;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(DELTA_CANCELLED_MSG.to_string());
        }
        let n = file
            .read(&mut read_buf)
            .map_err(|e| format!("leyendo {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        let mut seg_start = 0usize;
        let mut i = 0usize;
        while i < n {
            hash = (hash << 1).wrapping_add(DELTA_CDC_GEAR[read_buf[i] as usize]);
            chunk_len += 1;
            i += 1;
            if (chunk_len >= DELTA_CDC_MIN && (hash & DELTA_CDC_MASK) == 0)
                || chunk_len >= DELTA_CDC_MAX
            {
                current.extend_from_slice(&read_buf[seg_start..i]);
                let h = delta_chunk_hash_hex(&current);
                chunks.push((chunk_offset, current.len() as u32));
                hashes.push(h);
                chunk_offset += current.len() as u64;
                current.clear();
                chunk_len = 0;
                hash = 0;
                seg_start = i;
            }
        }
        if seg_start < n {
            current.extend_from_slice(&read_buf[seg_start..n]);
        }
    }
    if chunk_len > 0 {
        let h = delta_chunk_hash_hex(&current);
        chunks.push((chunk_offset, current.len() as u32));
        hashes.push(h);
    }
    Ok(DeltaSyncPlan { chunks, hashes })
}

fn delta_sync_body(hashes: &[String]) -> String {
    let mut body = String::with_capacity(16 + hashes.len() * 35);
    body.push_str("{\"hashes\":[");
    for (i, h) in hashes.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        body.push('"');
        body.push_str(h);
        body.push('"');
    }
    body.push_str("]}");
    body
}

fn delta_inflate_chunk(
    inflater: &mut flate2::Decompress,
    input: &[u8],
    out: &mut Vec<u8>,
    scratch: &mut [u8],
    finished: &mut bool,
    max_out: u64,
) -> Result<(), String> {
    out.clear();
    if *finished {
        if !input.is_empty() {
            return Err("datos comprimidos extra".to_string());
        }
        return Ok(());
    }
    let mut pos = 0usize;
    loop {
        let before_in = inflater.total_in();
        let before_out = inflater.total_out();
        let status = inflater
            .decompress(&input[pos..], scratch, flate2::FlushDecompress::None)
            .map_err(|e| format!("descomprimiendo flujo delta: {e}"))?;
        let consumed = (inflater.total_in() - before_in) as usize;
        let produced = (inflater.total_out() - before_out) as usize;
        pos += consumed;
        if produced > 0 {
            if out.len() as u64 + produced as u64 > max_out {
                return Err("flujo descomprimido demasiado grande".to_string());
            }
            out.extend_from_slice(&scratch[..produced]);
        }
        match status {
            flate2::Status::StreamEnd => {
                *finished = true;
                if pos < input.len() {
                    return Err("datos extra tras el final del flujo comprimido".to_string());
                }
                break;
            }
            _ => {
                if pos >= input.len() && produced < scratch.len() {
                    break;
                }
                if consumed == 0 && produced == 0 {
                    if pos >= input.len() {
                        break;
                    }
                    return Err("descompresión sin progreso".to_string());
                }
            }
        }
    }
    Ok(())
}

async fn delta_sync_file(
    client: &reqwest::Client,
    url: &str,
    old_path: &Path,
    temp_path: &Path,
    plan: &DeltaSyncPlan,
    expected_size: u64,
    expected_crc: u32,
    cancel: &AtomicBool,
    on_net: &mut (dyn FnMut(u64) -> Result<(), String> + Send),
) -> Result<(), String> {
    use futures_util::StreamExt;
    use std::io::{Read, Seek, SeekFrom};
    use tokio::io::AsyncWriteExt;
    let body = delta_sync_body(&plan.hashes);
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(DELTA_FIRST_BYTE_TIMEOUT_SECS),
        client
            .post(url)
            .header("Content-Type", "application/json")
            .body(body)
            .send(),
    )
    .await
    .map_err(|_| "el servidor tarda demasiado en iniciar la sincronización".to_string())?
    .map_err(|e| format!("sincronizando: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        return Err(format!("sincronización HTTP {status}"));
    }
    let mut old_file = std::fs::File::open(old_path)
        .map_err(|e| format!("abriendo archivo anterior: {e}"))?;
    let mut temp = tokio::fs::File::create(temp_path)
        .await
        .map_err(|e| format!("creando temporal: {e}"))?;
    let mut stream = res.bytes_stream();
    let mut inflater = flate2::Decompress::new(false);
    let mut inflate_finished = false;
    let mut scratch = vec![0u8; 64 * 1024];
    let mut inflated: Vec<u8> = Vec::with_capacity(256 * 1024);
    let mut frames: Vec<u8> = Vec::with_capacity(512 * 1024);
    let max_inflated_total = expected_size
        .saturating_add(expected_size / 4096)
        .saturating_add(1_000_000);
    let mut inflated_total: u64 = 0;
    let mut running_crc = 0xFFFF_FFFFu32;
    let mut file_bytes: u64 = 0;
    let mut ref_buf: Vec<u8> = Vec::new();
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(DELTA_CANCELLED_MSG.to_string());
        }
        let chunk = match tokio::time::timeout(
            std::time::Duration::from_secs(DELTA_STALL_TIMEOUT_SECS),
            stream.next(),
        )
        .await
        {
            Ok(Some(Ok(c))) => c,
            Ok(Some(Err(e))) => return Err(format!("sincronizando archivo: {e}")),
            Ok(None) => break,
            Err(_) => return Err("el servidor dejó de enviar la sincronización".to_string()),
        };
        if chunk.is_empty() {
            continue;
        }
        on_net(chunk.len() as u64)?;
        let remaining_inflated = max_inflated_total.saturating_sub(inflated_total).max(1);
        delta_inflate_chunk(
            &mut inflater,
            &chunk,
            &mut inflated,
            &mut scratch,
            &mut inflate_finished,
            remaining_inflated,
        )?;
        inflated_total += inflated.len() as u64;
        frames.extend_from_slice(&inflated);
        let mut pos = 0usize;
        while pos < frames.len() {
            if cancel.load(Ordering::SeqCst) {
                return Err(DELTA_CANCELLED_MSG.to_string());
            }
            let kind = frames[pos];
            if kind == 1 {
                if frames.len() - pos < 5 {
                    break;
                }
                let idx = u32::from_be_bytes([
                    frames[pos + 1],
                    frames[pos + 2],
                    frames[pos + 3],
                    frames[pos + 4],
                ]) as usize;
                pos += 5;
                let Some(&(offset, len)) = plan.chunks.get(idx) else {
                    return Err("referencia de bloque inválida".to_string());
                };
                ref_buf.resize(len as usize, 0);
                old_file
                    .seek(SeekFrom::Start(offset))
                    .map_err(|e| format!("leyendo archivo anterior: {e}"))?;
                old_file
                    .read_exact(&mut ref_buf)
                    .map_err(|e| format!("leyendo archivo anterior: {e}"))?;
                if file_bytes.saturating_add(len as u64) > expected_size {
                    return Err("el archivo reconstruido excede el tamaño esperado".to_string());
                }
                temp.write_all(&ref_buf)
                    .await
                    .map_err(|e| format!("escribiendo archivo: {e}"))?;
                running_crc = delta_crc32_update(running_crc, &ref_buf);
                file_bytes += len as u64;
            } else if kind == 0 {
                if frames.len() - pos < 5 {
                    break;
                }
                let len = u32::from_be_bytes([
                    frames[pos + 1],
                    frames[pos + 2],
                    frames[pos + 3],
                    frames[pos + 4],
                ]) as usize;
                if len > DELTA_CDC_MAX {
                    return Err("bloque literal inválido".to_string());
                }
                if frames.len() - pos < 5 + len {
                    break;
                }
                let data_end = pos + 5 + len;
                if file_bytes.saturating_add(len as u64) > expected_size {
                    return Err("el archivo reconstruido excede el tamaño esperado".to_string());
                }
                temp.write_all(&frames[pos + 5..data_end])
                    .await
                    .map_err(|e| format!("escribiendo archivo: {e}"))?;
                running_crc = delta_crc32_update(running_crc, &frames[pos + 5..data_end]);
                file_bytes += len as u64;
                pos = data_end;
            } else {
                return Err("frame de sincronización inválido".to_string());
            }
        }
        if pos > 0 {
            frames.drain(..pos);
        }
    }
    temp.flush()
        .await
        .map_err(|e| format!("terminando archivo: {e}"))?;
    drop(temp);
    if !inflate_finished {
        return Err("flujo de sincronización incompleto".to_string());
    }
    if !frames.is_empty() {
        return Err("frame de sincronización incompleto".to_string());
    }
    if file_bytes != expected_size {
        return Err(format!(
            "tamaño reconstruido inesperado ({file_bytes} != {expected_size})"
        ));
    }
    if (!running_crc) != expected_crc {
        return Err("la verificación CRC32 falló en la sincronización".to_string());
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct DeltaManifestFile {
    #[serde(default)]
    path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    crc32: u32,
    #[serde(default)]
    csize: Option<u64>,
    #[serde(default)]
    method: Option<u16>,
}

#[derive(serde::Deserialize)]
struct DeltaManifestArchive {
    #[serde(default)]
    size: u64,
}

#[derive(serde::Deserialize)]
struct DeltaManifest {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    sync_version: u32,
    #[serde(default)]
    archive: Option<DeltaManifestArchive>,
    #[serde(default)]
    files: Vec<DeltaManifestFile>,
}

#[tauri::command]
async fn delta_update_game(
    app: AppHandle,
    slug: String,
    dir: String,
    manifest_url: String,
    file_base_url: String,
    version: Option<String>,
    library_bases: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let slug = sanitize_slug(&slug);
    let target_version = String::from(version.unwrap_or_default()).trim().to_string();
    let target_dir = safe_game_dir(&app, &dir, library_bases.as_deref())?;

    let cancel_flag = {
        let reg = cancel_registry();
        let mut map = reg.lock().map_err(|e| e.to_string())?;
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(slug.clone(), Arc::clone(&flag));
        flag
    };
    let emit = |payload: serde_json::Value| {
        let _ = app.emit("ows-delta-progress", payload);
    };

    emit(serde_json::json!({ "slug": slug, "phase": "manifest" }));
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(DELTA_CONNECT_TIMEOUT_SECS))
        .build()
        .map_err(|e| format!("cliente delta: {e}"))?;

    let manifest_res = tokio::time::timeout(
        std::time::Duration::from_secs(DELTA_FIRST_BYTE_TIMEOUT_SECS),
        client.get(&manifest_url).send(),
    )
    .await
    .map_err(|_| "el servidor tarda demasiado en responder el manifiesto".to_string())?
    .map_err(|e| format!("manifiesto: {e}"))?;
    if !manifest_res.status().is_success() {
        let status = manifest_res.status();
        let body = manifest_res.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(160).collect();
        return Err(format!("manifiesto HTTP {status}: {snippet}"));
    }
    let manifest_text = manifest_res
        .text()
        .await
        .map_err(|e| format!("manifiesto inválido: {e}"))?;
    let manifest: DeltaManifest = serde_json::from_str(&manifest_text)
        .map_err(|e| format!("manifiesto inválido: {e}"))?;
    if !manifest.success {
        return Err("manifiesto no disponible".to_string());
    }
    if !manifest.slug.trim().is_empty() && !manifest.slug.trim().eq_ignore_ascii_case(&slug) {
        return Err("el manifiesto pertenece a otro proyecto".to_string());
    }
    let manifest_version = manifest.version.trim().to_string();
    if !target_version.is_empty() && !manifest_version.is_empty() {
        let a = target_version.trim_start_matches(['v', 'V']).to_lowercase();
        let b = manifest_version.trim_start_matches(['v', 'V']).to_lowercase();
        if a != b {
            return Err(format!(
                "versión del manifiesto ({manifest_version}) no coincide con la pedida ({target_version})"
            ));
        }
    }
    if manifest.files.is_empty() {
        return Err("manifiesto sin archivos".to_string());
    }
    let mut manifest_map: HashMap<String, DeltaEntry> = HashMap::new();
    for f in &manifest.files {
        if let Some(rel) = sanitize_delta_rel_path(&f.path) {
            let key = rel.to_lowercase();
            if !manifest_map.contains_key(&key) {
                manifest_map.insert(key, DeltaEntry {
                    rel,
                    size: f.size,
                    crc32: f.crc32,
                    csize: f.csize,
                    method: f.method,
                });
            }
        }
    }
    if manifest_map.is_empty() {
        return Err("manifiesto sin rutas válidas".to_string());
    }

    let local_map = delta_collect_local(&target_dir)?;
    let mut to_download: Vec<DeltaTask> = Vec::new();
    let mut reused_files = 0usize;
    let mut network_total = 0u64;
    for (key, entry) in manifest_map.iter() {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(DELTA_CANCELLED_MSG.to_string());
        }
        let local_path = local_map.get(key).map(|(_, p)| p.clone());
        let same = if let Some(path) = local_path.as_ref() {
            match std::fs::metadata(path) {
                Ok(meta) if meta.len() == entry.size => {
                    delta_crc32_file(path, &cancel_flag)? == entry.crc32
                }
                _ => false,
            }
        } else {
            false
        };
        if same {
            reused_files += 1;
            continue;
        }
        let use_raw = entry.method == Some(8)
            && matches!(entry.csize, Some(c) if c < entry.size);
        let transfer_est = if use_raw {
            entry.csize.unwrap_or(entry.size)
        } else {
            entry.size
        };
        network_total = network_total.saturating_add(transfer_est);
        let sync_from = if manifest.sync_version >= DELTA_SYNC_VERSION
            && entry.method == Some(8)
            && entry.csize.is_some()
            && entry.size >= DELTA_SYNC_MIN_FILE_SIZE
        {
            local_path.filter(|p| p.is_file())
        } else {
            None
        };
        to_download.push(DeltaTask {
            rel: entry.rel.clone(),
            size: entry.size,
            crc32: entry.crc32,
            csize: entry.csize,
            use_raw,
            sync_from,
        });
    }
    to_download.sort_by(|a, b| a.rel.to_lowercase().cmp(&b.rel.to_lowercase()));
    let archive_cost_limit = manifest
        .archive
        .as_ref()
        .map(|a| a.size)
        .filter(|s| *s > 0);
    if let Some(archive_size) = archive_cost_limit {
        if network_total.saturating_mul(10) >= archive_size.saturating_mul(9) {
            return Err(
                "la actualización incremental no es más liviana que el instalador completo"
                    .to_string(),
            );
        }
    }
    let progress_total = network_total;
    let sync_url_base = delta_sync_url_from_file_base(&file_base_url);
    let mut obsolete: Vec<PathBuf> = local_map
        .iter()
        .filter(|(k, _)| !manifest_map.contains_key(*k))
        .map(|(_, (_, p))| p.clone())
        .collect();
    obsolete.sort();

    let files_total = manifest_map.len();
    let files_to_download = to_download.len();
    emit(serde_json::json!({
        "slug": slug,
        "phase": "prepare",
        "files_total": files_total,
        "files_to_download": files_to_download,
        "total": progress_total,
        "downloaded": 0
    }));

    let mut downloaded_total = 0u64;
    let mut progress_downloaded = 0u64;
    let mut files_done = 0usize;
    let mut sync_files_used = 0usize;
    let ver_param = if !manifest_version.is_empty() {
        manifest_version.as_str()
    } else {
        target_version.as_str()
    };
    for (idx, task) in to_download.iter().enumerate() {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(DELTA_CANCELLED_MSG.to_string());
        }
        let rel = task.rel.as_str();
        let size = task.size;
        let expected_crc = task.crc32;
        let target = delta_target_path(&target_dir, rel);
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("carpeta {}: {e}", parent.display()))?;
        }
        let temp = target.with_file_name(format!(".ows-delta-{}-{}.part", std::process::id(), idx));
        let task_estimate = if task.use_raw {
            task.csize.unwrap_or(size)
        } else {
            size
        };
        let mut sync_ok = false;
        if let (Some(old_path), Some(sync_base)) = (task.sync_from.as_ref(), sync_url_base.as_ref()) {
            let mut plan_opt: Option<DeltaSyncPlan> = None;
            match delta_collect_local_chunks(old_path, &cancel_flag) {
                Ok(plan) => {
                    if !plan.chunks.is_empty() {
                        let body = delta_sync_body(&plan.hashes);
                        if body.len() <= DELTA_SYNC_MAX_BODY_BYTES {
                            plan_opt = Some(plan);
                        }
                    }
                }
                Err(e) => {
                    if e.to_lowercase().contains("cancelad") {
                        return Err(e);
                    }
                }
            }
            if let Some(plan) = plan_opt {
                let sep = if sync_base.contains('?') { '&' } else { '?' };
                let mut sync_url = format!("{}{}path={}", sync_base, sep, delta_percent_encode(rel));
                if !ver_param.is_empty() {
                    sync_url.push_str("&version=");
                    sync_url.push_str(&delta_percent_encode(ver_param));
                }
                let mut sync_net = 0u64;
                let mut cost_exceeded = false;
                let sync_result = {
                    let mut last_emit =
                        std::time::Instant::now() - std::time::Duration::from_secs(1);
                    let mut on_net = |n: u64| -> Result<(), String> {
                        downloaded_total += n;
                        progress_downloaded += n;
                        sync_net += n;
                        if let Some(limit) = archive_cost_limit {
                            if downloaded_total.saturating_mul(10) >= limit.saturating_mul(9) {
                                cost_exceeded = true;
                                return Err(
                                    "la actualización incremental no es más liviana que el instalador completo"
                                        .to_string(),
                                );
                            }
                        }
                        if last_emit.elapsed() >= std::time::Duration::from_millis(120) {
                            last_emit = std::time::Instant::now();
                            emit(serde_json::json!({
                                "slug": slug,
                                "phase": "downloading",
                                "downloaded": if progress_total > 0 {
                                    progress_downloaded.min(progress_total)
                                } else {
                                    progress_downloaded
                                },
                                "total": progress_total,
                                "files_done": files_done,
                                "files_total": files_total,
                                "files_to_download": files_to_download,
                                "current_path": rel
                            }));
                        }
                        Ok(())
                    };
                    delta_sync_file(
                        &client,
                        &sync_url,
                        old_path,
                        &temp,
                        &plan,
                        size,
                        expected_crc,
                        &cancel_flag,
                        &mut on_net,
                    )
                    .await
                };
                match sync_result {
                    Ok(()) => {
                        sync_ok = true;
                        progress_downloaded = progress_downloaded
                            .saturating_add(task_estimate.saturating_sub(sync_net));
                    }
                    Err(e) => {
                        progress_downloaded = progress_downloaded.saturating_sub(sync_net);
                        let _ = tokio::fs::remove_file(&temp).await;
                        if cost_exceeded || e.to_lowercase().contains("cancelad") {
                            return Err(e);
                        }
                    }
                }
            }
        }
        if sync_ok {
            sync_files_used += 1;
        } else {
            let sep = if file_base_url.contains('?') { '&' } else { '?' };
            let mut url = format!("{}{}path={}", file_base_url, sep, delta_percent_encode(rel));
            if !ver_param.is_empty() {
                url.push_str("&version=");
                url.push_str(&delta_percent_encode(ver_param));
            }
            let use_raw = task.use_raw;
            if use_raw {
                url.push_str("&raw=1");
            }
            let res = tokio::time::timeout(
                std::time::Duration::from_secs(DELTA_FIRST_BYTE_TIMEOUT_SECS),
                client.get(&url).send(),
            )
            .await
            .map_err(|_| format!("el servidor tarda demasiado en enviar {rel}"))?
            .map_err(|e| format!("archivo {rel}: {e}"))?;
            if !res.status().is_success() {
                let status = res.status();
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(format!("archivo {rel}: HTTP {status}"));
            }
            let mut file = tokio::fs::File::create(&temp)
                .await
                .map_err(|e| format!("temporal {rel}: {e}"))?;
            let mut stream = res.bytes_stream();
            use futures_util::StreamExt;
            use tokio::io::AsyncWriteExt;
            let expected_net = if use_raw {
                task.csize.unwrap_or(size)
            } else {
                size
            };
            let mut inflater = if use_raw {
                Some(flate2::Decompress::new(false))
            } else {
                None
            };
            let mut inflate_finished = false;
            let mut scratch = vec![0u8; 64 * 1024];
            let mut inflated: Vec<u8> = Vec::with_capacity(64 * 1024);
            let mut file_bytes = 0u64;
            let mut file_net_bytes = 0u64;
            let mut running_crc = 0xFFFF_FFFFu32;
            let mut last_emit = std::time::Instant::now() - std::time::Duration::from_secs(1);
            loop {
                if cancel_flag.load(Ordering::SeqCst) {
                    drop(file);
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(DELTA_CANCELLED_MSG.to_string());
                }
                let chunk = match tokio::time::timeout(
                    std::time::Duration::from_secs(DELTA_STALL_TIMEOUT_SECS),
                    stream.next(),
                )
                .await
                {
                    Ok(Some(Ok(c))) => c,
                    Ok(Some(Err(e))) => {
                        drop(file);
                        let _ = tokio::fs::remove_file(&temp).await;
                        return Err(format!("archivo {rel}: {e}"));
                    }
                    Ok(None) => break,
                    Err(_) => {
                        drop(file);
                        let _ = tokio::fs::remove_file(&temp).await;
                        return Err(format!("el servidor dejó de enviar {rel}"));
                    }
                };
                if chunk.is_empty() {
                    continue;
                }
                file_net_bytes += chunk.len() as u64;
                downloaded_total += chunk.len() as u64;
                progress_downloaded += chunk.len() as u64;
                if let Some(limit) = archive_cost_limit {
                    if downloaded_total.saturating_mul(10) >= limit.saturating_mul(9) {
                        drop(file);
                        let _ = tokio::fs::remove_file(&temp).await;
                        return Err(
                            "la actualización incremental no es más liviana que el instalador completo"
                                .to_string(),
                        );
                    }
                }
                if let Some(decoder) = inflater.as_mut() {
                    let remaining = size.saturating_sub(file_bytes).max(1);
                    if let Err(e) = delta_inflate_chunk(
                        decoder,
                        &chunk,
                        &mut inflated,
                        &mut scratch,
                        &mut inflate_finished,
                        remaining,
                    ) {
                        drop(file);
                        let _ = tokio::fs::remove_file(&temp).await;
                        return Err(format!("archivo {rel}: {e}"));
                    }
                    if !inflated.is_empty() {
                        if let Err(e) = file.write_all(&inflated).await {
                            drop(file);
                            let _ = tokio::fs::remove_file(&temp).await;
                            return Err(format!("escribiendo {rel}: {e}"));
                        }
                        running_crc = delta_crc32_update(running_crc, &inflated);
                        file_bytes += inflated.len() as u64;
                        if file_bytes > size {
                            drop(file);
                            let _ = tokio::fs::remove_file(&temp).await;
                            return Err(format!("archivo {rel}: tamaño inesperado"));
                        }
                    }
                } else {
                    if let Err(e) = file.write_all(&chunk).await {
                        drop(file);
                        let _ = tokio::fs::remove_file(&temp).await;
                        return Err(format!("escribiendo {rel}: {e}"));
                    }
                    running_crc = delta_crc32_update(running_crc, &chunk);
                    file_bytes += chunk.len() as u64;
                }
                if last_emit.elapsed() >= std::time::Duration::from_millis(120) {
                    last_emit = std::time::Instant::now();
                    emit(serde_json::json!({
                        "slug": slug,
                        "phase": "downloading",
                        "downloaded": if progress_total > 0 {
                            progress_downloaded.min(progress_total)
                        } else {
                            progress_downloaded
                        },
                        "total": progress_total,
                        "files_done": files_done,
                        "files_total": files_total,
                        "files_to_download": files_to_download,
                        "current_path": rel
                    }));
                }
            }
            if let Err(e) = file.flush().await {
                drop(file);
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(format!("escribiendo {rel}: {e}"));
            }
            drop(file);
            if use_raw {
                if !inflate_finished {
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(format!("archivo {rel}: el flujo comprimido quedó incompleto"));
                }
                if file_net_bytes != expected_net {
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(format!(
                        "archivo {rel}: tamaño comprimido inesperado ({file_net_bytes} != {expected_net})"
                    ));
                }
            }
            if file_bytes != size {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(format!("archivo {rel}: tamaño inesperado ({file_bytes} != {size})"));
            }
            if (!running_crc) != expected_crc {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(format!("archivo {rel}: la verificación CRC32 falló"));
            }
        }
        if target.exists() {
            if std::fs::remove_file(&target).is_err() {
                clear_readonly(&target);
                std::fs::remove_file(&target).map_err(|e| format!("reemplazando {rel}: {e}"))?;
            }
        }
        if let Err(e) = std::fs::rename(&temp, &target) {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("moviendo {rel}: {e}"));
        }
        files_done += 1;
        emit(serde_json::json!({
            "slug": slug,
            "phase": "downloading",
            "downloaded": if progress_total > 0 {
                progress_downloaded.min(progress_total)
            } else {
                progress_downloaded
            },
            "total": progress_total,
            "files_done": files_done,
            "files_total": files_total,
            "files_to_download": files_to_download,
            "current_path": ""
        }));
    }

    let mut deleted_files = 0usize;
    let mut skipped_deletes = 0usize;
    if !obsolete.is_empty() {
        emit(serde_json::json!({
            "slug": slug,
            "phase": "cleanup",
            "downloaded": if progress_total > 0 {
                progress_downloaded.min(progress_total)
            } else {
                progress_downloaded
            },
            "total": progress_total,
            "files_done": files_done,
            "files_total": files_total
        }));
    }
    for path in obsolete {
        if path.exists() {
            if std::fs::remove_file(&path).is_ok() {
                deleted_files += 1;
            } else {
                clear_readonly(&path);
                if std::fs::remove_file(&path).is_ok() {
                    deleted_files += 1;
                } else {
                    skipped_deletes += 1;
                }
            }
        }
    }
    if deleted_files > 0 || skipped_deletes > 0 {
        delta_prune_empty_dirs(&target_dir, true);
    }
    emit(serde_json::json!({
        "slug": slug,
        "phase": "done",
        "downloaded": progress_total,
        "total": progress_total,
        "files_done": files_done,
        "files_total": files_total,
        "deleted_files": deleted_files
    }));

    Ok(serde_json::json!({
        "ok": true,
        "slug": slug,
        "version": if manifest_version.is_empty() { target_version } else { manifest_version },
        "files_total": files_total,
        "files_to_download": files_to_download,
        "downloaded_files": files_done,
        "downloaded_bytes": downloaded_total,
        "sync_files": sync_files_used,
        "reused_files": reused_files,
        "deleted_files": deleted_files,
        "skipped_delete_files": skipped_deletes
    }))
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            get_library_dir,
            download_installer,
            cancel_download,
            extract_zip,
            find_game_exe,
            launch_game,
    download_hub_app,
    run_hub_app_installer,
            game_dir_size,
            uninstall_game,
            sweep_pending_removals,
            delta_update_game,
            prepare_hub_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running OWS Hub");
}

#[cfg(test)]
mod tests {
    use super::*;

    // tmp/ows-hub-test/{root/juego/sub, otra-raiz/juego2}. Se construye una
    // sola vez (los tests corren en paralelo: nada de remove_dir_all aquí).
    fn make_tree() -> PathBuf {
        static ONCE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        ONCE.get_or_init(|| {
            let base = std::env::temp_dir().join("ows-hub-test");
            let root = base.join("root");
            let game = root.join("juego");
            let _ = std::fs::create_dir_all(game.join("sub"));
            let _ = std::fs::write(game.join("sub").join("data.bin"), vec![0u8; 2048]);
            let _ = std::fs::write(root.join("sibling.txt"), b"x");
            let _ = std::fs::create_dir_all(base.join("otra-raiz").join("juego2"));
            std::fs::canonicalize(&base).unwrap()
        })
        .clone()
    }

    #[test]
    fn acepta_hija_directa_de_la_biblioteca() {
        let base = make_tree();
        let roots = vec![std::fs::canonicalize(base.join("root")).unwrap()];
        let game = std::fs::canonicalize(base.join("root").join("juego")).unwrap();
        assert!(resolve_game_dir(&game, &roots).is_ok());
    }

    #[test]
    fn acepta_una_de_varias_roots() {
        let base = make_tree();
        let roots = vec![
            std::fs::canonicalize(base.join("root")).unwrap(),
            std::fs::canonicalize(base.join("otra-raiz")).unwrap(),
        ];
        let game = std::fs::canonicalize(base.join("otra-raiz").join("juego2")).unwrap();
        assert!(resolve_game_dir(&game, &roots).is_ok());
    }

    #[test]
    fn rechaza_la_raiz_misma() {
        let base = make_tree();
        let root = std::fs::canonicalize(base.join("root")).unwrap();
        assert!(resolve_game_dir(&root, &[root.clone()]).is_err());
    }

    #[test]
    fn rechaza_nietos_y_hermanos() {
        let base = make_tree();
        let roots = vec![std::fs::canonicalize(base.join("root")).unwrap()];
        // nieto: root/juego/sub  -> no es hijo directo
        let sub = std::fs::canonicalize(base.join("root").join("juego").join("sub")).unwrap();
        assert!(resolve_game_dir(&sub, &roots).is_err());
        // hermano: base/otra-raiz -> fuera de la raiz
        let fuera = std::fs::canonicalize(base.join("otra-raiz")).unwrap();
        assert!(resolve_game_dir(&fuera, &roots).is_err());
    }

    #[test]
    fn dir_size_cuenta_los_archivos() {
        let base = make_tree();
        let game = base.join("root").join("juego");
        assert_eq!(dir_size(&game), 2048);
    }

    #[test]
    fn clear_readonly_habilita_el_borrado() {
        // Contrato real de clear_readonly: quitar el atributo de verdad.
        // (En Windows moderno borrar un archivo solo lectura suele funcionar
        // igual, asi que no se exige que remove_dir_all falle antes.)
        let base = std::env::temp_dir().join("ows-hub-test-ro");
        let game = base.join("game");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(game.join("data")).unwrap();
        let file = game.join("data").join("asset.bin");
        std::fs::write(&file, vec![7u8; 4096]).unwrap();

        // Marcar en solo lectura de verdad (attrib, no Permissions::set_readonly,
        // que en Windows solo cambia el valor en memoria).
        let st = std::process::Command::new("attrib")
            .arg("+R")
            .arg(file.display().to_string())
            .stdout(std::process::Stdio::null())
            .status();
        if !st.map(|s| s.success()).unwrap_or(false) {
            return; // entorno sin attrib: nada que verificar
        }
        assert!(
            std::fs::metadata(&file).unwrap().permissions().readonly(),
            "attrib +R deberia marcar el archivo como solo lectura"
        );

        clear_readonly(&game);
        assert!(
            !std::fs::metadata(&file).unwrap().permissions().readonly(),
            "clear_readonly debe quitar el atributo de verdad"
        );
        let _ = std::fs::remove_dir_all(&game);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn carpeta_apartada_para_borrado_diferido() {
        // Fase 2: si no se puede borrar, la carpeta se aparta con el sufijo
        // y sweep_pending_removals la limpia al siguiente arranque.
        let base = std::env::temp_dir().join("ows-hub-test-park");
        let root = base.join("library");
        let game = root.join("juego");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(game.join("data")).unwrap();
        std::fs::write(game.join("data").join("a.bin"), vec![1u8; 128]).unwrap();

        let parked = PathBuf::from(format!(
            "{}{}",
            game.to_string_lossy(),
            PENDING_SUFFIX
        ));
        std::fs::rename(&game, &parked).unwrap();
        assert!(!game.exists(), "la carpeta original debe desaparecer ya");
        assert!(parked.exists());
        assert!(parked.to_string_lossy().ends_with(PENDING_SUFFIX));

        // El sweep la borra (logica aislada de safe_game_dir para poder testear).
        clear_readonly(&parked);
        assert!(std::fs::remove_dir_all(&parked).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn delta_crc32_estandar() {
        assert_eq!(!delta_crc32_update(0xFFFF_FFFF, b"123456789"), 0xCBF4_3926);
        assert_eq!(!delta_crc32_update(0xFFFF_FFFF, b""), 0);
    }

    #[test]
    fn delta_rutas_seguras() {
        assert_eq!(sanitize_delta_rel_path("Data/level.bin"), Some("Data/level.bin".to_string()));
        assert_eq!(sanitize_delta_rel_path("Data\\level.bin"), Some("Data/level.bin".to_string()));
        assert_eq!(sanitize_delta_rel_path("./Data//level.bin"), Some("Data/level.bin".to_string()));
        assert_eq!(sanitize_delta_rel_path("../evil.txt"), None);
        assert_eq!(sanitize_delta_rel_path("Data/../../evil.txt"), None);
        assert_eq!(sanitize_delta_rel_path("/abs.txt"), None);
        assert_eq!(sanitize_delta_rel_path("C:/x.txt"), None);
        assert_eq!(sanitize_delta_rel_path("Data/"), None);
    }

    #[test]
    fn delta_percent_encode_query() {
        assert_eq!(delta_percent_encode("Data/level 1.bin"), "Data%2Flevel%201.bin");
        assert_eq!(delta_percent_encode("a-b_c.d~"), "a-b_c.d~");
    }

    #[test]
    fn friendly_uninstall_error_traduce_por_codigo_no_por_texto() {
        // El texto sale en el idioma del sistema: hay que mirar el codigo.
        let denied = std::io::Error::from_raw_os_error(5);
        let running = friendly_uninstall_error(&denied, true);
        assert!(running.contains("abierto"), "esperado mensaje de juego abierto: {running}");

        let sharing = std::io::Error::from_raw_os_error(32);
        assert!(friendly_uninstall_error(&sharing, false).contains("en uso"));

        let otro = std::io::Error::from_raw_os_error(3);
        assert!(friendly_uninstall_error(&otro, false).contains("codigo 3"));
    }

    fn delta_test_stream(len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut state: u32 = 0x1234_5678;
        for b in out.iter_mut() {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *b = (state & 0xff) as u8;
        }
        out
    }

    #[test]
    fn delta_chunk_hash_prefijo_sha256() {
        assert_eq!(
            delta_chunk_hash_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223"
        );
        assert_eq!(delta_chunk_hash_hex(b""), "e3b0c44298fc1c149afbf4c8996fb924");
    }

    #[test]
    fn delta_sync_url_desde_file_base() {
        assert_eq!(
            delta_sync_url_from_file_base("https://x.test/ows-updates/projects/juego/file"),
            Some("https://x.test/ows-updates/projects/juego/sync".to_string())
        );
        assert_eq!(
            delta_sync_url_from_file_base("https://x.test/ows-updates/projects/juego/file/"),
            Some("https://x.test/ows-updates/projects/juego/sync".to_string())
        );
        assert_eq!(delta_sync_url_from_file_base("https://x.test/filex"), None);
    }

    #[test]
    fn delta_cdc_coincide_con_el_servidor() {
        let data = delta_test_stream(3 * 1024 * 1024);
        let dir = std::env::temp_dir().join("ows-hub-test-delta-cdc");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sintetico.bin");
        std::fs::write(&path, &data).unwrap();
        let plan = delta_collect_local_chunks(&path, &AtomicBool::new(false)).unwrap();
        let expected: &[(u64, u32, &str)] = &[
            (0, 29601, "8fb6cbeab1bccf4c7fb726ab5288c700"),
            (29601, 9309, "0f118461fa036ffcd2f29b101bf461c2"),
            (38910, 35312, "fabe9b08a0b1063e95aeaaec3a70b0eb"),
            (74222, 35141, "288866db5b699980a368eb478732f6fa"),
            (109363, 50512, "c324b8ef75e3bb777a6c333a0e641da2"),
            (159875, 109209, "1d363f08922e1ebfa74e7f21ce9f59ac"),
            (269084, 207291, "1c563d385fcd3531425385d738fa9b87"),
            (476375, 11130, "411ae289c24019399458ce1ad1c4cc12"),
            (487505, 11640, "26e42235c30c5146205332a0451f8fc4"),
            (499145, 84308, "aaf487afff8c1df9270e5858880e6da4"),
            (583453, 49123, "2b52ffecd8eeb28fee2c3e3b48f08e43"),
            (632576, 49354, "510c7463dc321e676445d31a9d1eeb55"),
            (681930, 20861, "925d278e1494b3e0ef2220f9d6857566"),
            (702791, 164856, "abb504281dbd2c0a4a7534077671c228"),
            (867647, 13496, "ce9b27d70e6634fdf30d63bc153cdac1"),
            (881143, 14218, "bf0e84a532789e0904d2b902052aa322"),
            (895361, 64761, "288b2f6f5f5d65a2f27e09d7da599b1a"),
            (960122, 115631, "91785543897f39b99a2bef6bd3b19a86"),
            (1075753, 10919, "da911be144f4a66eec63691784796204"),
            (1086672, 156216, "c1024fe337d91ea3c9d63ff6f961d056"),
            (1242888, 89046, "5f9bc210f840b0d46122881520a9202a"),
            (1331934, 44099, "647a461330538d0f369d28d253a8502b"),
            (1376033, 16805, "c26d27d79db764fb17ba4de0c76cddf2"),
            (1392838, 26945, "be1bfc9f7e83f14c540b9958748e3f69"),
            (1419783, 74629, "2dbb29916da9512e44f9875ae6859da6"),
            (1494412, 8883, "637aaa872a1609de8d6c52c2bfea1dcf"),
            (1503295, 42742, "c4c04ba68d6ce133a5f83330602bc27f"),
            (1546037, 93996, "0255aa29eee4850dad09b9b017113c90"),
            (1640033, 65101, "0366ed4a0972b6ad5745058a894d1e54"),
            (1705134, 94498, "3144d3b88f2641b0c5bed9b79e3fa1da"),
            (1799632, 54243, "7e33e7fb6452830cb17c3484872c6fc9"),
            (1853875, 56759, "ce83c2a869ddcb31431c5403811761a8"),
            (1910634, 106656, "f1bf5fa9fa464fbe8b4ff370d44c9fb9"),
            (2017290, 123853, "b772edff159dd317cbc2cc96ce41c4bb"),
            (2141143, 148867, "7ef5781df70a7f51e03ad4e097b3a7b1"),
            (2290010, 157406, "551edc92d3011f9635af662477b034c2"),
            (2447416, 33397, "28d69552c85d2ce57c051f4a0429c648"),
            (2480813, 20806, "f7926c3ef9f765fde423eaa5858d6af0"),
            (2501619, 158142, "b64b2080417c8075e06fa9684a8ecc8a"),
            (2659761, 100819, "6563ed6e438e3e3e6c285503de4e87b2"),
            (2760580, 22974, "9364ecec1b5916607ab83a6fe972e9c3"),
            (2783554, 9481, "3a77436cc0bdb8a67c3ca7b585e4d6dc"),
            (2793035, 29511, "d688adcfa37547d3ae0ce0322562f210"),
            (2822546, 133150, "53d9a2daf4f6a52eedb643eb8aed9abf"),
            (2955696, 102471, "b58cee423eb5051471bc9914a0711162"),
            (3058167, 87561, "4bdfbb3385f6416ee978aa01d651c4f0"),
        ];
        assert_eq!(plan.chunks.len(), expected.len());
        assert_eq!(plan.hashes.len(), expected.len());
        for (i, (off, len, hash)) in expected.iter().enumerate() {
            assert_eq!(plan.chunks[i], (*off, *len), "bloque {i} offset/largo");
            assert_eq!(plan.hashes[i], *hash, "bloque {i} hash");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn delta_inflate_flujo_por_partes() {
        use std::io::Write;
        let payload: Vec<u8> = (0..200_000usize)
            .map(|i| ((i * 31 + i / 7) % 251) as u8)
            .collect();
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&payload).unwrap();
        let compressed = enc.finish().unwrap();

        let mut inflater = flate2::Decompress::new(false);
        let mut out: Vec<u8> = Vec::new();
        let mut all: Vec<u8> = Vec::new();
        let mut scratch = vec![0u8; 4096];
        let mut finished = false;
        for piece in compressed.chunks(777) {
            delta_inflate_chunk(&mut inflater, piece, &mut out, &mut scratch, &mut finished, 1_000_000)
                .unwrap();
            all.extend_from_slice(&out);
        }
        assert!(finished, "el flujo debio terminar");
        assert_eq!(all, payload);

        let mut extra = compressed.clone();
        extra.push(0);
        let mut inflater = flate2::Decompress::new(false);
        let mut finished = false;
        assert!(delta_inflate_chunk(
            &mut inflater,
            &extra,
            &mut out,
            &mut scratch,
            &mut finished,
            1_000_000
        )
        .is_err());

        let mut inflater = flate2::Decompress::new(false);
        let mut finished = false;
        assert!(delta_inflate_chunk(
            &mut inflater,
            &compressed,
            &mut out,
            &mut scratch,
            &mut finished,
            10
        )
        .is_err());
    }

    fn delta_test_serve(body: Vec<u8>, status: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body_len = body.len();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end;
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) => return,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = p + 4;
                            break;
                        }
                    }
                    Err(_) => return,
                }
            }
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let content_len = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(_) => break,
                }
            }
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        });
        format!("http://{addr}/sync")
    }

    #[test]
    fn delta_sync_reconstruye_y_verifica() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("ows-hub-test-delta-sync");
        let _ = std::fs::create_dir_all(&dir);
        let old_data = delta_test_stream(700_000);
        let old_path = dir.join("old.bin");
        std::fs::write(&old_path, &old_data).unwrap();
        let cancel = AtomicBool::new(false);
        let plan = delta_collect_local_chunks(&old_path, &cancel).unwrap();
        assert!(plan.chunks.len() >= 3);
        let slice = |c: &(u64, u32)| -> &[u8] {
            let (off, len) = *c;
            &old_data[off as usize..(off as usize + len as usize)]
        };
        let first = plan.chunks[0];
        let mid_idx = plan.chunks.len() / 2;
        let mid = plan.chunks[mid_idx];
        let last_idx = plan.chunks.len() - 1;
        let last = plan.chunks[last_idx];
        let lit1 = b"literal nuevo uno 1234567890 ".repeat(10);
        let lit2 = b"otro bloque literal distinto! ".repeat(37);
        let mut expected_data: Vec<u8> = Vec::new();
        expected_data.extend_from_slice(slice(&first));
        expected_data.extend_from_slice(&lit1);
        expected_data.extend_from_slice(slice(&mid));
        expected_data.extend_from_slice(&lit2);
        expected_data.extend_from_slice(slice(&last));
        let mut frames: Vec<u8> = Vec::new();
        frames.push(1);
        frames.extend_from_slice(&0u32.to_be_bytes());
        frames.push(0);
        frames.extend_from_slice(&(lit1.len() as u32).to_be_bytes());
        frames.extend_from_slice(&lit1);
        frames.push(1);
        frames.extend_from_slice(&(mid_idx as u32).to_be_bytes());
        frames.push(0);
        frames.extend_from_slice(&(lit2.len() as u32).to_be_bytes());
        frames.extend_from_slice(&lit2);
        frames.push(1);
        frames.extend_from_slice(&(last_idx as u32).to_be_bytes());
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&frames).unwrap();
        let body = enc.finish().unwrap();
        let body_len = body.len();
        let expected_size = expected_data.len() as u64;
        let expected_crc = !delta_crc32_update(0xFFFF_FFFF, &expected_data);
        let client = reqwest::Client::new();

        let url = delta_test_serve(body.clone(), "200 OK");
        let temp_path = dir.join("reconstruido.part");
        let _ = std::fs::remove_file(&temp_path);
        let mut total_net = 0u64;
        let result = tauri::async_runtime::block_on(async {
            let mut on_net = |n: u64| -> Result<(), String> {
                total_net += n;
                Ok(())
            };
            delta_sync_file(
                &client,
                &url,
                &old_path,
                &temp_path,
                &plan,
                expected_size,
                expected_crc,
                &cancel,
                &mut on_net,
            )
            .await
        });
        assert!(result.is_ok(), "delta_sync_file: {result:?}");
        assert_eq!(total_net, body_len as u64);
        assert_eq!(std::fs::read(&temp_path).unwrap(), expected_data);
        let _ = std::fs::remove_file(&temp_path);

        let bad_url = delta_test_serve(body, "200 OK");
        let bad_temp = dir.join("reconstruido-malo.part");
        let _ = std::fs::remove_file(&bad_temp);
        let result_bad = tauri::async_runtime::block_on(async {
            let mut on_net = |_n: u64| -> Result<(), String> { Ok(()) };
            delta_sync_file(
                &client,
                &bad_url,
                &old_path,
                &bad_temp,
                &plan,
                expected_size,
                expected_crc ^ 1,
                &cancel,
                &mut on_net,
            )
            .await
        });
        let err = result_bad.expect_err("CRC incorrecto debe fallar");
        assert!(err.to_lowercase().contains("crc"), "error inesperado: {err}");
        let _ = std::fs::remove_file(&bad_temp);
        let _ = std::fs::remove_file(&old_path);
    }
}