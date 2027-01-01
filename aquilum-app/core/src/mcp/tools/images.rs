use super::super::vault::Vault;
use super::workspace::requested_vault;
use super::{content, optional_text, require_write, text, tool, workspace_property};
use crate::app_core::Core;
use crate::files::attachments::{attachments_dir, resolve_attachments_impl, IMAGE_EXTENSIONS};
use crate::files::error::FileCommandError;
use crate::files::gate;
use crate::search::paths::{canonical_path, has_extension, is_hidden, strip_root};
use crate::search::wiki::{parser, target};
use serde_json::{json, Value};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests;

const SIZE_LIMIT: u64 = 128 * 1024 * 1024;
const FORBIDDEN: &str = r#"<>:"/\|?*#"#;

pub type ContentOpener<'a> = &'a mut dyn FnMut(&str) -> std::io::Result<fs::File>;

pub fn definitions() -> Vec<Value> {
    vec![
        tool(
            "import_image",
            "Скопировать картинку в базу знаний по пути к файлу: сами байты в вызове не передаются. Принимаются png, jpg, jpeg, gif, webp, bmp и svg, не больше 128 МБ. Исходный файл не меняется. Возвращает path — путь от корня базы для ссылки ![[path]] — и created. Если такой файл с тем же содержимым уже есть, вернётся его путь и created=false; если содержимое другое, вызов вернёт ошибку и ничего не перезапишет.",
            json!({
                "name": { "type": "string", "description": "Имя файла в базе вместе с расширением, например «схема.png»" },
                "path": { "type": "string", "description": "Полный путь к файлу картинки, который может прочитать Aquilum. На Android для файла из закрытой папки другого приложения — content:// URI, на который Aquilum (com.dmitriy.aquilum) выдано право чтения через grantUriPermission" },
                "folder": { "type": "string", "description": "Папка от корня базы, создаётся автоматически; «.» — корень базы. По умолчанию папка вложений из настроек Aquilum" },
                "workspace": workspace_property(),
            }),
            &["name", "path"],
        ),
        tool(
            "export_image",
            "Получить картинку из базы знаний. Байты в JSON не передаются. path — путь от корня базы или имя файла из ссылки ![[…]]. В ответе path — путь от корня базы, mimeType и size. На Android внешний API добавляет uri: content:// ссылку с временным правом чтения только для вызвавшего приложения; файл читают через ContentResolver. В MCP на компьютере в ответе file — полный путь, который локальный вызывающий может открыть. Нужно право чтения. Принимаются png, jpg, jpeg, gif, webp, bmp и svg.",
            json!({
                "path": { "type": "string", "description": "Путь картинки от корня базы, например «Files/схема.png», или имя файла «схема.png», если оно в базе однозначно" },
                "workspace": workspace_property(),
            }),
            &["path"],
        ),
    ]
}

pub fn call(core: &Core, name: &str, arguments: &Value, content: Option<ContentOpener>) -> Option<Result<Value, String>> {
    match name {
        "import_image" => Some(import_image(core, arguments, content)),
        "export_image" => Some(export_image(core, arguments)),
        _ => None,
    }
}

fn import_image(core: &Core, arguments: &Value, opener: Option<ContentOpener>) -> Result<Value, String> {
    require_write(core)?;
    let vault = requested_vault(core, arguments)?;
    let name = file_name(&text(arguments, "name")?)?;
    let source = content(arguments, "path")?;
    let folder = destination(core, &vault, arguments)?;
    let path = folder.join(&name);
    let relative = vault.relative(&path);
    if is_hidden(&vault.root, &path) {
        return Err(format!("Служебные папки базы недоступны для картинок: {relative}"));
    }
    if parser::attachments(&format!("![[{relative}]]")) != [relative.as_str()] || target::base_part(&relative).is_some() {
        return Err(format!("Такой путь нельзя вставить ссылкой ![[…]]: {relative}"));
    }
    let bytes = read_source(source.trim(), opener)?;
    check_image(&name, &source, &bytes)?;
    let created = store(core, &folder, &path, &relative, &bytes)?;
    Ok(json!({ "path": relative, "workspace": vault.root.to_string_lossy(), "created": created }))
}

fn file_name(name: &str) -> Result<String, String> {
    if name.contains(['/', '\\']) {
        return Err("Имя файла не должно содержать разделители пути — папку передайте аргументом folder".to_owned());
    }
    if let Some(symbol) = name.chars().find(|symbol| FORBIDDEN.contains(*symbol) || symbol.is_control()) {
        return Err(format!("Недопустимый символ «{}» в имени файла: {name}", symbol.escape_debug()));
    }
    if !has_extension(Path::new(name), &IMAGE_EXTENSIONS) {
        return Err(format!("Имя файла должно оканчиваться расширением картинки ({}): {name}", IMAGE_EXTENSIONS.join(", ")));
    }
    Ok(name.to_owned())
}

fn destination(core: &Core, vault: &Vault, arguments: &Value) -> Result<PathBuf, String> {
    if arguments.get("folder").is_some_and(|folder| !folder.is_null() && !folder.is_string()) {
        return Err("Аргумент «folder» должен быть строкой".to_owned());
    }
    let folder = match optional_text(arguments, "folder") {
        None => attachments_dir(&core.settings.get_config().files.folder, &vault.root, None),
        Some(folder) if matches!(folder.as_str(), "." | "./" | "/") => vault.root.clone(),
        Some(folder) => vault.folder(&folder)?,
    };
    let existing = folder.ancestors().find(|ancestor| fs::symlink_metadata(ancestor).is_ok());
    if existing.is_none_or(|ancestor| strip_root(&canonical_path(&vault.root), &canonical_path(ancestor)).is_none()) {
        return Err(format!("Путь вне базы знаний: {}", folder.display()));
    }
    Ok(folder)
}

fn read_source(source: &str, opener: Option<ContentOpener>) -> Result<Vec<u8>, String> {
    let unreadable = |error: std::io::Error| match error.kind() {
        ErrorKind::NotFound => format!("Файл не найден: {source}"),
        _ => format!("Не удалось прочитать файл {source}: {error}"),
    };
    let file = if has_scheme(source, "content://") {
        let open = opener.ok_or_else(|| format!("Ссылки content:// читаются только через API для приложений на Android: {source}"))?;
        open(source).map_err(|error| format!("Не удалось прочитать {source}: {error}"))?
    } else {
        let path = local_path(source)?;
        if !fs::metadata(&path).map_err(unreadable)?.is_file() {
            return Err(format!("Это не файл: {source}"));
        }
        fs::File::open(&path).map_err(unreadable)?
    };
    let too_large = || format!("Картинка больше {} МБ: {source}", SIZE_LIMIT / 1024 / 1024);
    let expected = file.metadata().map_or(0, |metadata| metadata.len());
    if expected > SIZE_LIMIT {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(expected as usize);
    file.take(SIZE_LIMIT + 1).read_to_end(&mut bytes).map_err(unreadable)?;
    if bytes.len() as u64 > SIZE_LIMIT {
        return Err(too_large());
    }
    Ok(bytes)
}

fn has_scheme(source: &str, scheme: &str) -> bool {
    source.get(..scheme.len()).is_some_and(|head| head.eq_ignore_ascii_case(scheme))
}

fn local_path(source: &str) -> Result<PathBuf, String> {
    let path = if has_scheme(source, "file://") {
        url::Url::parse(source).ok().and_then(|url| url.to_file_path().ok())
    } else {
        Some(PathBuf::from(source)).filter(|path| path.is_absolute())
    };
    path.ok_or_else(|| format!("Нужен полный путь к файлу картинки: {source}"))
}

fn check_image(name: &str, source: &str, bytes: &[u8]) -> Result<(), String> {
    let vector = has_extension(Path::new(name), &["svg"]);
    let fits = if vector { is_svg(bytes) } else { is_raster(bytes) };
    if fits {
        return Ok(());
    }
    let expected = if vector { "SVG".to_owned() } else { "PNG, JPEG, GIF, WebP или BMP".to_owned() };
    Err(format!("Содержимое файла {source} — не картинка {expected}"))
}

fn export_image(core: &Core, arguments: &Value) -> Result<Value, String> {
    let vault = requested_vault(core, arguments)?;
    let requested = image_path(arguments)?;
    let path = locate(&vault, &requested)?;
    let root = canonical_path(&vault.root);
    let relative = crate::search::paths::relative_slash_path(&root, &path);
    if is_hidden(&root, &path) {
        return Err(format!(
            "Служебные папки базы недоступны для картинок: {relative}"
        ));
    }
    if !has_extension(&path, &IMAGE_EXTENSIONS) {
        return Err(format!(
            "Это не картинка поддерживаемого формата ({}): {relative}",
            IMAGE_EXTENSIONS.join(", ")
        ));
    }
    let metadata =
        fs::metadata(&path).map_err(|error| format!("Не удалось прочитать {relative}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("Это не файл: {relative}"));
    }
    check_stored_image(&path, &relative)?;
    Ok(json!({
        "path": relative,
        "file": path.to_string_lossy(),
        "mimeType": mime_type(&path),
        "size": metadata.len(),
        "workspace": root.to_string_lossy(),
    }))
}

fn image_path(arguments: &Value) -> Result<String, String> {
    optional_text(arguments, "path").ok_or_else(|| {
        let given = arguments
            .as_object()
            .map(|fields| fields.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        if given.is_empty() {
            "Не заполнен аргумент «path»: аргументов не передано вовсе".to_owned()
        } else {
            format!(
                "Не заполнен аргумент «path»; переданы: {}",
                given.join(", ")
            )
        }
    })
}

fn locate(vault: &Vault, input: &str) -> Result<PathBuf, String> {
    let direct = vault.file_path(input)?;
    if direct.is_file() {
        return inside(vault, direct);
    }
    if !input.contains(['/', '\\']) {
        match named(vault, input) {
            Ok(Some(found)) => return inside(vault, vault.root.join(found)),
            Ok(None) => {}
            Err(error) => return Err(error),
        }
        if let Some(resolved) =
            resolve_attachments_impl(&vault.root, &vault.root, vec![input.to_owned()])
                .into_iter()
                .next()
                .flatten()
        {
            return inside(vault, vault.root.join(resolved));
        }
    }
    Err(format!("Картинка не найдена: {input}"))
}

fn named(vault: &Vault, name: &str) -> Result<Option<String>, String> {
    let wanted = name.to_lowercase();
    let mut matches = walkdir::WalkDir::new(&vault.root)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0 || !crate::search::paths::is_hidden_name(entry.file_name())
        })
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(&wanted)
        })
        .filter(|entry| has_extension(entry.path(), &IMAGE_EXTENSIONS))
        .map(|entry| vault.relative(entry.path()))
        .collect::<Vec<_>>();
    matches.sort();
    matches.dedup();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        _ => Err(format!(
            "Несколько картинок с таким именем, укажите путь: {}",
            matches.join(", ")
        )),
    }
}

fn inside(vault: &Vault, path: PathBuf) -> Result<PathBuf, String> {
    let canonical = canonical_path(&path);
    let root = canonical_path(&vault.root);
    if strip_root(&root, &canonical).is_none() {
        return Err(format!("Путь вне базы знаний: {}", path.to_string_lossy()));
    }
    if !canonical.is_file() {
        return Err(format!("Картинка не найдена: {}", vault.relative(&path)));
    }
    Ok(canonical)
}

fn check_stored_image(path: &Path, relative: &str) -> Result<(), String> {
    let vector = has_extension(path, &["svg"]);
    let bytes = if vector {
        fs::read(path).map_err(|error| format!("Не удалось прочитать {relative}: {error}"))?
    } else {
        let mut file = fs::File::open(path)
            .map_err(|error| format!("Не удалось прочитать {relative}: {error}"))?;
        let mut header = vec![0; 32];
        let read = file
            .read(&mut header)
            .map_err(|error| format!("Не удалось прочитать {relative}: {error}"))?;
        header.truncate(read);
        header
    };
    let fits = if vector {
        is_svg(&bytes)
    } else {
        is_raster(&bytes)
    };
    if fits {
        return Ok(());
    }
    let expected = if vector {
        "SVG".to_owned()
    } else {
        "PNG, JPEG, GIF, WebP или BMP".to_owned()
    };
    Err(format!(
        "Содержимое файла {relative} — не картинка {expected}"
    ))
}

fn is_raster(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
        || is_bmp(bytes)
}

fn is_bmp(bytes: &[u8]) -> bool {
    let header = bytes.get(14..18).and_then(|field| field.try_into().ok()).map(u32::from_le_bytes);
    bytes.starts_with(b"BM") && matches!(header, Some(12 | 16 | 40 | 52 | 56 | 64 | 108 | 124))
}

fn is_svg(bytes: &[u8]) -> bool {
    let options = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| roxmltree::Document::parse_with_options(text, options).ok())
        .is_some_and(|document| document.root_element().tag_name().name() == "svg")
}

fn store(core: &Core, folder: &Path, path: &Path, relative: &str, bytes: &[u8]) -> Result<bool, String> {
    if fs::symlink_metadata(path).is_ok() {
        return same_file(path, relative, bytes);
    }
    fs::create_dir_all(folder).map_err(|error| format!("Не удалось создать папку для {relative}: {error}"))?;
    match gate::create_binary(core, path, bytes) {
        Ok(_) => Ok(true),
        Err(FileCommandError::AlreadyExists { .. }) => same_file(path, relative, bytes),
        Err(error) => Err(error.to_string()),
    }
}

fn same_file(path: &Path, relative: &str, bytes: &[u8]) -> Result<bool, String> {
    let same = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() == bytes.len() as u64)
        && fs::read(path).is_ok_and(|stored| stored == bytes);
    if same {
        Ok(false)
    } else {
        Err(format!("В базе уже есть другой файл с таким именем: {relative}"))
    }
}

fn mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}
