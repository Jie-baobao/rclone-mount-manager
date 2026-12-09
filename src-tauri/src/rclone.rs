use crate::model::{Connection, Protocol};
use crate::store;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use tauri::{AppHandle, Manager};

/// rclone 远程名统一加前缀，避免和用户自己的 remote 冲突
pub fn remote_name(id: &str) -> String {
    format!("rmm_{id}")
}

/// conf 里已保存密码的 remote id 集合。
///
/// 密码现在主要存**系统凭据库**（Windows 凭据管理器 / macOS 钥匙串），
/// conf 只在凭据库不可用时兜底。表单的「已保存密码 / 必填」提示以这里为准——
/// 不能凭占位符猜，否则用户会以为输过密码，实际 rclone 发的是空密码
/// （`attempted logon is invalid` 就是这么来的）。
pub fn saved_password_ids(app: &AppHandle) -> std::collections::HashSet<String> {
    let conf_text = store::rclone_conf_path(app)
        .and_then(|p| fs::read_to_string(p).map_err(|e| e.to_string()))
        .unwrap_or_default();
    let mut out = std::collections::HashSet::new();
    for conn in crate::store::load_connections_raw(app) {
        let section = remote_name(&conn.id);
        if crate::credentials::get_password(app, &conn.id).is_some()
            || section_pass(&conf_text, &section).is_some()
        {
            out.insert(conn.id);
        }
    }
    out
}

/// 把「加密密码是否已保存」回填到连接列表上（表单的「已保存 / 必填」提示靠它）。
/// 由 `store::load_connections` 统一调用，避免两边互相递归。
pub fn fill_crypt_state(app: &AppHandle, list: &mut [Connection]) {
    let conf_text = store::rclone_conf_path(app)
        .and_then(|p| fs::read_to_string(p).map_err(|e| e.to_string()))
        .unwrap_or_default();
    for c in list.iter_mut() {
        let cs = crypt_section_name(&c.id);
        c.has_crypt_password = c.crypt
            && (crate::credentials::get_password(app, &crypt_cred_key(&c.id)).is_some()
                || section_value(&conf_text, &cs, &["password"]).is_some());
    }
}

/// 凭据库里加密密码的 user 键：和连接主密码分开存，两者不能互相覆盖
pub fn crypt_cred_key(id: &str) -> String {
    format!("{id}#crypt")
}

/// 加密目录在 conf 里的 section 名（`rmm_x_crypt`），与底层 remote 并列存在
pub fn crypt_section_name(id: &str) -> String {
    format!("{}_crypt", remote_name(id))
}

/// 取 conf 里某 section 的某个键值（`pass` / `secret_access_key` / `password`…）
fn section_value(text: &str, section: &str, keys: &[&str]) -> Option<String> {
    let mut cur = String::new();
    let mut out = None;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            cur = t[1..t.len() - 1].to_string();
            continue;
        }
        if cur == section {
            // 兼容 `pass = x` / `pass=x` 两种写法（用户可能手改过 conf）
            if let Some((k, v)) = t.split_once('=') {
                if keys.contains(&k.trim()) && !v.trim().is_empty() {
                    out = Some(v.trim().to_string());
                }
            }
        }
    }
    out
}

/// 取 conf 里某 section 的 pass / secret_access_key 值（兜底路径用）
fn section_pass(text: &str, section: &str) -> Option<String> {
    section_value(text, section, &["pass", "secret_access_key"])
}

/// 重写某 section 的密码行：`Some(line)` = 删掉旧密码行后注入这一行，
/// `None` = 把密码行从这一节里删掉。其它 section 原样保留。
fn rewrite_section_pass(text: &str, section: &str, inject: Option<String>) -> String {
    rewrite_section_keys(text, section, &["pass", "secret_access_key"], inject)
}

fn rewrite_section_keys(
    text: &str,
    section: &str,
    keys: &[&str],
    inject: Option<String>,
) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut injected = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            // 上一节到此为止：该注入还没注入就补在节尾
            if cur == section && !injected {
                if let Some(l) = &inject {
                    out.push(l.clone());
                }
                injected = true;
            }
            cur = t[1..t.len() - 1].to_string();
            out.push(line.to_string());
            continue;
        }
        if cur == section {
            // 本节里的旧密码行一律拿掉（要注入的稍后统一补）
            if let Some((k, _)) = t.split_once('=') {
                if keys.contains(&k.trim()) {
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    if cur == section && !injected {
        if let Some(l) = &inject {
            out.push(l.clone());
        }
    }
    let mut s = out.join("\n");
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// 带密码的「会话配置」：持久 conf 里不落密码（密码在系统凭据库），
/// 每次起 rclone / 探测 / 查容量时，把密码注入这份临时 conf 再交给 `--config`。
/// 每个连接一份、内容按连接隔离；应用退出 / 卸载 / 删除连接时清理。
pub fn session_conf_path(app: &AppHandle, id: &str) -> Result<PathBuf, String> {
    let dir = store::config_dir(app)?.join("session");
    fs::create_dir_all(&dir).map_err(|e| format!("创建会话配置目录失败：{e}"))?;
    Ok(dir.join(format!("{}.conf", remote_name(id))))
}

/// 把某 section 里残留的密码搬进凭据库（成功才从 conf 删掉）。
/// 迁移成功返回 true，调用方据此决定要不要回写持久 conf。
fn migrate_pass_to_keyring(
    app: &AppHandle,
    text: &mut String,
    section: &str,
    cred: &str,
    keys: &[&str],
) -> bool {
    let Some(p) = section_value(text.as_str(), section, keys) else {
        return false;
    };
    match crate::credentials::get_password(app, cred) {
        None => {
            if crate::credentials::set_password(app, cred, &p).is_ok() {
                *text = rewrite_section_keys(text.as_str(), section, keys, None);
                true
            } else {
                false
            }
        }
        // 两边都有且一致：以凭据库为准，conf 里这份清掉
        Some(existing) if existing == p => {
            *text = rewrite_section_keys(text.as_str(), section, keys, None);
            true
        }
        _ => false,
    }
}

/// 生成（或刷新）某连接的会话 conf，返回路径。
///
/// 顺带做迁移：持久 conf 里还留着旧版密码而凭据库没有时，搬进凭据库、从 conf 删掉。
/// 凭据库不可用时回退：conf 里的密码原样保留，会话 conf = 持久 conf 的拷贝。
pub fn session_conf(app: &AppHandle, conn: &Connection) -> Result<PathBuf, String> {
    let conf_path = store::rclone_conf_path(app)?;
    let mut text = fs::read_to_string(&conf_path).unwrap_or_default();
    let section = remote_name(&conn.id);
    let crypt_section = crypt_section_name(&conn.id);
    let crypt_keys: [&str; 2] = ["password", "password2"];
    let mut dirty = false;

    // 旧版迁移：conf 有密码、凭据库没有 → 搬进凭据库并从 conf 清掉
    dirty |= migrate_pass_to_keyring(app, &mut text, &section, &conn.id, &["pass", "secret_access_key"]);
    if conn.crypt {
        dirty |= migrate_pass_to_keyring(
            app,
            &mut text,
            &crypt_section,
            &crypt_cred_key(&conn.id),
            &crypt_keys,
        );
    }
    if dirty {
        store::write_atomic(&conf_path, &text)?;
    }

    let obscured = crate::credentials::get_password(app, &conn.id)
        // 凭据库失败时的兜底：conf 里可能还有（write_remote 写进去的）
        .or_else(|| section_pass(&text, &section));

    let mut content = match obscured {
        Some(p) => {
            let key = if conn.protocol.is_s3() {
                "secret_access_key"
            } else {
                "pass"
            };
            rewrite_section_pass(&text, &section, Some(format!("{key} = {p}")))
        }
        None => text,
    };

    // 加密目录的密码同样注入（两行一起补：password 必填，password2 有才补）
    if conn.crypt {
        let cp = crate::credentials::get_password(app, &crypt_cred_key(&conn.id))
            .or_else(|| section_value(&content, &crypt_section, &crypt_keys));
        if let Some(p) = cp {
            let mut inject = format!("password = {p}");
            if let Some(salt) = section_value(&content, &crypt_section, &["password2"]) {
                inject.push('\n');
                inject.push_str(&format!("password2 = {salt}"));
            }
            content = rewrite_section_keys(&content, &crypt_section, &crypt_keys, Some(inject));
        }
    }

    let out_path = session_conf_path(app, &conn.id)?;
    // 探测每 15 秒就会调一次，内容没变就不重写（省掉无谓的写盘与 .bak 翻滚）
    let same = fs::read_to_string(&out_path)
        .map(|old| old == content)
        .unwrap_or(false);
    if !same {
        store::write_atomic(&out_path, &content)?;
    }
    Ok(out_path)
}

/// 删掉某连接的会话 conf（卸载 / 删除连接时调用，尽力而为）
pub fn delete_session_conf(app: &AppHandle, id: &str) {
    if let Ok(p) = session_conf_path(app, id) {
        let _ = fs::remove_file(p);
    }
}

/// 底层 remote 的远程路径（`remote:子路径`），不含加密层。
///
/// - SMB：`rmm_x:共享名/子目录`（rclone 的 smb 后端**没有** `path` 配置项，
///   共享名与子目录只能写在远程路径里）
/// - FTP / SFTP：`rmm_x:子目录`
/// - S3：`rmm_x:bucket/前缀`
/// - WebDAV：`rmm_x:`（子路径已经在 conf 的 `url` 里拼好了，这里再拼会重复）
pub fn base_spec(conn: &Connection) -> String {
    let base = remote_name(&conn.id);
    if conn.protocol.is_webdav() {
        return format!("{base}:");
    }
    // Windows 用户习惯用反斜杠写共享里的目录，rclone 只认正斜杠
    let sub = conn.path.trim().replace('\\', "/");
    let sub = sub.trim_matches('/');
    if sub.is_empty() {
        format!("{base}:")
    } else {
        format!("{base}:{sub}")
    }
}

/// 实际交给 `rclone mount` / `lsd` / `about` 的远程路径。
///
/// 开了加密目录时，这一层是 crypt 段的 `rmm_x_crypt:`——加解密由 rclone 在本地做，
/// 底层仍是 `base_spec()` 指向的位置，所以不要在这里再拼子路径（会变成 crypt 内部的相对路径）。
pub fn remote_spec(conn: &Connection) -> String {
    if conn.crypt {
        format!("{}:", crypt_section_name(&conn.id))
    } else {
        base_spec(conn)
    }
}

/// 老版本把共享名写进了 conf 的 `path = ...`（rclone 各后端都没有这个键），
/// 升级后统一改成写进远程路径。这里把残留的清掉，避免 rclone 报未知配置项。
pub fn migrate_legacy_conf(app: &AppHandle) -> Result<(), String> {
    // 会话 conf 是上次运行的陈旧产物（里面可能带密码），启动先清空，需要时懒生成
    if let Ok(dir) = store::config_dir(app).map(|d| d.join("session")) {
        if dir.is_dir() {
            let _ = fs::remove_dir_all(&dir);
        }
    }

    let conf_path = store::rclone_conf_path(app)?;
    let Ok(existing) = fs::read_to_string(&conf_path) else {
        return Ok(());
    };
    let mut out: Vec<String> = Vec::new();
    let mut changed = false;
    // 当前 section 的 type；只有 smb/ftp/sftp 需要处理
    let mut kind = String::new();
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            kind.clear();
            out.push(line.to_string());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("type") {
            if let Some(v) = rest.trim_start().strip_prefix('=') {
                kind = v.trim().to_ascii_lowercase();
            }
            out.push(line.to_string());
            continue;
        }
        let is_legacy_path = trimmed.starts_with("path")
            && trimmed
                .strip_prefix("path")
                .map(|r| r.trim_start().starts_with('='))
                .unwrap_or(false);
        if is_legacy_path && matches!(kind.as_str(), "smb" | "ftp" | "sftp") {
            changed = true;
            continue;
        }
        out.push(line.to_string());
    }

    // 密码迁移：conf 里的 pass → 系统凭据库（迁移成功才从 conf 里删；
    // 凭据库不可用时保留在 conf，行为与旧版一致）
    let text = if changed { out.join("\n") } else { existing.clone() };
    let mut text = text;
    let mut migrated = false;
    for c in store::load_connections_raw(app) {
        let section = remote_name(&c.id);
        if let Some(p) = section_pass(&text, &section) {
            let stored = crate::credentials::get_password(app, &c.id);
            match stored {
                None => {
                    if crate::credentials::set_password(app, &c.id, &p).is_ok() {
                        text = rewrite_section_pass(&text, &section, None);
                        migrated = true;
                    }
                }
                Some(existing_p) if existing_p == p => {
                    // 两边都有且一致：以凭据库为准，conf 里这份清掉
                    text = rewrite_section_pass(&text, &section, None);
                    migrated = true;
                }
                _ => {}
            }
        }
    }
    if changed || migrated {
        store::write_atomic(&conf_path, &text)?;
    }
    Ok(())
}

/// 按优先级查找 rclone 可执行文件：
/// 1. 环境变量 RCLONE_PATH
/// 2. 与本程序同目录（打包时可把 rclone 放进来，实现"开箱即用"）
/// 3. 应用配置目录下的 bin/
/// 4. 系统 PATH
pub fn find_rclone(app: &AppHandle) -> Option<PathBuf> {
    candidates(app).into_iter().next().map(|(p, _)| p)
}

/// rclone 的来源，界面上要区分「内置 / 用户更新过 / 系统装的」
pub fn find_rclone_with_source(app: &AppHandle) -> Option<(PathBuf, &'static str)> {
    candidates(app).into_iter().next()
}

/// 按优先级列出所有可能的 rclone 位置：
/// 1. 环境变量 RCLONE_PATH（用户显式指定，最高优先级）
/// 2. 应用配置目录 bin/（用户点「更新」后放这里的版本，优先于内置版本）
/// 3. 本程序同目录 / bin 子目录（便携用法）
/// 4. 安装包内置的 resources 目录
/// 5. 系统 PATH
fn candidates(app: &AppHandle) -> Vec<(PathBuf, &'static str)> {
    let exe = if cfg!(windows) { "rclone.exe" } else { "rclone" };
    let mut out: Vec<(PathBuf, &'static str)> = Vec::new();

    if let Ok(p) = std::env::var("RCLONE_PATH") {
        let p = PathBuf::from(p);
        if p.is_file() {
            out.push((p, "env"));
        }
    }

    if let Ok(dir) = store::config_dir(app) {
        let cand = dir.join("bin").join(exe);
        if cand.is_file() {
            out.push((cand, "updated"));
        }
    }

    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            for cand in [dir.join(exe), dir.join("bin").join(exe)] {
                if cand.is_file() {
                    out.push((cand, "sidecar"));
                }
            }
        }
    }

    // 安装包内置的 rclone（Tauri 会把 resources 原样复制进去）
    if let Ok(res) = app.path().resource_dir() {
        for cand in [
            res.join("resources").join("rclone").join(exe),
            res.join("rclone").join(exe),
        ] {
            if cand.is_file() {
                out.push((cand, "bundled"));
            }
        }
    }

    if let Ok(paths) = std::env::var("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(exe);
            if cand.is_file() {
                out.push((cand, "path"));
            }
        }
    }

    out
}

pub fn require_rclone(app: &AppHandle) -> Result<PathBuf, String> {
    find_rclone(app).ok_or_else(|| {
        "未找到 rclone。请安装 rclone 并加入 PATH，或把 rclone 可执行文件放到本程序同目录下。"
            .to_string()
    })
}

fn command_for(rclone: &Path) -> Command {
    let mut cmd = Command::new(rclone);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 用 rclone 自己的算法混淆密码（不是加密，但足以避免明文出现在配置文件里）
pub fn obscure(app: &AppHandle, plain: &str) -> Result<String, String> {
    let rclone = require_rclone(app)?;
    let out = command_for(&rclone)
        .arg("obscure")
        .arg(plain)
        .output()
        .map_err(|e| format!("执行 rclone obscure 失败：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "rclone obscure 失败：{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// 规范化 WebDAV 地址：
/// - 没写协议时补 http://
/// - 没写端口时补上端口（不少 NAS 的 WebDAV 走非标端口，漏了会打到 80 端口的反代上）
/// - 自动拼接子路径
pub fn normalize_webdav_url(host: &str, port: u16, path: &str) -> String {
    let raw = host.trim().trim_end_matches('/');
    let url = if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };

    // 注意：必须从协议之后开始找斜杠，否则 "http://" 里的双斜杠会被当成路径分隔符，
    // 拼出 "http:5005//192.168.50.4" 这种非法地址（rclone 报 builder error）。
    let scheme_end = url.find("://").map(|i| i + 3).unwrap_or(0);
    let after_scheme = &url[scheme_end..];
    let (authority, rest) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, ""),
    };

    // IPv6 字面量形如 [::1]:5005，只有 "]" 之后的冒号才是端口
    let has_port = match authority.rfind(']') {
        Some(idx) => authority[idx..].contains(':'),
        None => authority.contains(':'),
    };

    let is_https = url.starts_with("https://");
    let default_port = if is_https { port == 443 } else { port == 80 };
    let mut out = format!("{}{}", &url[..scheme_end], authority);
    if !has_port && !default_port {
        out.push(':');
        out.push_str(&port.to_string());
    }

    // 地址里自带的子路径（例如 https://example.com/dav）要保留
    out.push_str(rest.trim_end_matches('/'));

    let sub = path.trim().trim_matches('/');
    if !sub.is_empty() {
        out.push('/');
        out.push_str(sub);
    }
    out
}

/// 加密目录（crypt 段）的密码输入。
///
/// `password` / `salt` 是**明文**（`None` 或空串表示"沿用已存的，别动"）；
/// 想把已存密码彻底清掉要显式 `clear`。已存在的数据是靠这对密码解开的，
/// 所以"清空输入框"绝不能理解成"删掉密码"。
#[derive(Default)]
pub struct CryptInput<'a> {
    pub password: Option<&'a str>,
    pub salt: Option<&'a str>,
    /// 已 obscure 的密码（导入配置时用，优先于 `password`，不必再走一次 rclone）
    pub obscured: Option<&'a str>,
    pub clear: bool,
}

impl<'a> CryptInput<'a> {
    /// 不动密码（只重建 crypt 段的结构，密码沿用 conf / 凭据库里的）
    pub fn keep() -> Self {
        Self::default()
    }
}

/// 把一条连接写进 rclone.conf 中名为 `rmm_<id>` 的 section（开了加密则连带 `rmm_<id>_crypt`）。
/// 只动自己那两节，用户其它 remote 原样保留。
pub fn upsert_remote(
    app: &AppHandle,
    conn: &Connection,
    plain_password: Option<&str>,
    crypt: CryptInput<'_>,
) -> Result<(), String> {
    write_remote(app, conn, PasswordSource::Plain(plain_password), crypt)
}

/// 导入连接配置时用：密码已经是 rclone obscure 过的字符串，直接落盘即可。
pub fn upsert_remote_obscured(
    app: &AppHandle,
    conn: &Connection,
    obscured: Option<&str>,
    crypt: CryptInput<'_>,
) -> Result<(), String> {
    write_remote(app, conn, PasswordSource::Obscured(obscured), crypt)
}

/// 密码来源：明文（需先 obscure）或已混淆（导入时直接写）。
enum PasswordSource<'a> {
    Plain(Option<&'a str>),
    Obscured(Option<&'a str>),
}

fn write_remote(
    app: &AppHandle,
    conn: &Connection,
    source: PasswordSource<'_>,
    crypt: CryptInput<'_>,
) -> Result<(), String> {
    let conf_path = store::rclone_conf_path(app)?;
    let existing = fs::read_to_string(&conf_path).unwrap_or_default();
    let section = remote_name(&conn.id);
    let crypt_section = crypt_section_name(&conn.id);
    // crypt 段完全由本应用托管：每次重建，所以先把要继承的旧密码捞出来
    let old_crypt_pass = section_value(&existing, &crypt_section, &["password"]);
    let old_crypt_salt = section_value(&existing, &crypt_section, &["password2"]);

    let mut kept: Vec<String> = Vec::new();
    let mut skipping = false;
    let mut old_pass: Option<String> = None;
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let name = &trimmed[1..trimmed.len() - 1];
            // crypt 段一律丢弃重建（关掉加密时也顺手清理干净）
            skipping = name == section || name == crypt_section;
            if skipping {
                continue;
            }
        }
        if skipping {
            if let Some((k, v)) = trimmed.split_once('=') {
                let k = k.trim();
                if (k == "pass" || k == "secret_access_key") && !v.trim().is_empty() {
                    old_pass = Some(v.trim().to_string());
                }
            }
            continue;
        }
        kept.push(line.to_string());
    }
    while kept.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        kept.pop();
    }

    let mut body = Vec::new();
    body.push(format!("[{section}]"));
    body.push(format!("type = {}", conn.protocol.as_rclone_type()));

    match conn.protocol {
        Protocol::S3 => {
            let provider = if conn.s3_provider.trim().is_empty() {
                "Other".to_string()
            } else {
                conn.s3_provider.trim().to_string()
            };
            body.push(format!("provider = {provider}"));
            let endpoint = conn.host.trim().trim_end_matches('/');
            if !endpoint.is_empty() {
                body.push(format!("endpoint = {endpoint}"));
            }
            if !conn.region.trim().is_empty() {
                body.push(format!("region = {}", conn.region.trim()));
            }
            if conn.s3_path_style {
                body.push("force_path_style = true".into());
            }
            if !conn.user.is_empty() {
                body.push(format!("access_key_id = {}", conn.user));
            }
        }
        Protocol::Webdav => {
            body.push(format!(
                "url = {}",
                normalize_webdav_url(&conn.host, conn.port, &conn.path)
            ));
            body.push("vendor = other".into());
        }
        _ => {
            let host = conn
                .host
                .trim()
                .trim_start_matches("smb://")
                .trim_end_matches('/');
            body.push(format!("host = {host}"));
            body.push(format!("port = {}", conn.port));
            // 共享名 / 子目录不写进 conf：rclone 的 smb/ftp/sftp 后端都没有 `path` 键，
            // 写进去是无效配置。真正的路径由 `remote_spec()` 拼到 `remote:共享名/子目录`。
        }
    }

    if !conn.user.is_empty() && !conn.protocol.is_s3() {
        body.push(format!("user = {}", conn.user));
    }
    // SMB 域 / 工作组：微软账户（MicrosoftAccount）和域环境认证需要；
    // 留空就不写，rclone 用默认工作组（老机器是 WORKGROUP）
    if conn.protocol == Protocol::Smb && !conn.domain.trim().is_empty() {
        body.push(format!("domain = {}", conn.domain.trim()));
    }
    // ---- 密码：主存系统凭据库，conf 只在凭据库不可用时兜底 ----
    //
    // 新密码（明文 / 已混淆）先尝试进凭据库：成功则 conf 里**不写**密码，
    // 旧密码行一并清掉；失败（Linux 无凭据服务等）回退为写进 conf——行为与
    // 旧版一致。编辑时没输新密码：凭据库里有就顺手把 conf 里的旧密码迁走。
    let secret_key = if conn.protocol.is_s3() {
        "secret_access_key"
    } else {
        "pass"
    };
    let mut fallback_pass: Option<String> = old_pass.clone();
    match &source {
        PasswordSource::Plain(Some(p)) if !p.is_empty() => {
            let obscured = obscure(app, p)?;
            if crate::credentials::set_password(app, &conn.id, &obscured).is_ok() {
                fallback_pass = None;
            } else {
                fallback_pass = Some(obscured);
            }
        }
        PasswordSource::Obscured(Some(o)) if !o.is_empty() => {
            if crate::credentials::set_password(app, &conn.id, o).is_ok() {
                fallback_pass = None;
            } else {
                fallback_pass = Some(o.to_string());
            }
        }
        _ => {
            // 没输新密码：凭据库里有存量的话，conf 里的旧密码可以迁走（置 None 会在
            // 下面被 rewrite_section_pass 删掉）；没有就沿用 conf 里的（Linux 兜底路径）
            if crate::credentials::get_password(app, &conn.id).is_some() {
                fallback_pass = None;
            } else if let Some(p) = old_pass.clone() {
                // 升级场景：conf 里还留着旧密码、凭据库是空的，顺手搬过去，
                // 下一次保存/挂载就完成迁移，不用等用户重新输入
                if crate::credentials::set_password(app, &conn.id, &p).is_ok() {
                    fallback_pass = None;
                }
            }
        }
    }

    // ---- 加密目录（rclone crypt）----
    //
    // crypt 段是一个"包装层"：`remote = rmm_x:共享名/子目录` 指向真正的后端，
    // 密码单独一把（存凭据库，key 加 `#crypt` 后缀），加解密由 rclone 在本地做。
    if conn.crypt {
        let cred = crypt_cred_key(&conn.id);
        let mut pass_for_conf: Option<String> = None;
        if crypt.clear {
            crate::credentials::delete_password(app, &cred);
        } else if let Some(o) = crypt.obscured.filter(|s| !s.is_empty()) {
            if crate::credentials::set_password(app, &cred, o).is_err() {
                pass_for_conf = Some(o.to_string());
            }
        } else if let Some(p) = crypt.password.map(str::trim).filter(|p| !p.is_empty()) {
            let o = obscure(app, p)?;
            if crate::credentials::set_password(app, &cred, &o).is_err() {
                pass_for_conf = Some(o);
            }
        } else if crate::credentials::get_password(app, &cred).is_none() {
            // 没输新密码、凭据库里也没有：沿用 conf 里的旧值（升级 / 换机首启）
            pass_for_conf = old_crypt_pass.clone();
        }

        // password2（salt）填了才换，没填沿用旧的：填错或误清空会让已有数据永久解不开
        let salt_for_conf = match crypt.salt.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => Some(obscure(app, s)?),
            None => old_crypt_salt.clone(),
        };

        body.push(String::new());
        body.push(format!("[{crypt_section}]"));
        body.push("type = crypt".into());
        body.push(format!("remote = {}", base_spec(conn)));
        if let Some(p) = &pass_for_conf {
            body.push(format!("password = {p}"));
        }
        if let Some(s) = &salt_for_conf {
            body.push(format!("password2 = {s}"));
        }
        body.push(format!(
            "filename_encryption = {}",
            match conn.crypt_filename.as_str() {
                "obfuscate" => "obfuscate",
                "off" => "off",
                _ => "standard",
            }
        ));
        body.push(format!(
            "directory_name_encryption = {}",
            // rclone 的硬性约束：文件名不加密时目录名也不能加密，否则启动直接报错
            if conn.crypt_dir_names && conn.crypt_filename != "off" {
                "true"
            } else {
                "false"
            }
        ));
    } else if crypt.clear {
        crate::credentials::delete_password(app, &crypt_cred_key(&conn.id));
    }

    let mut text = kept.join("\n");
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(&body.join("\n"));
    text.push('\n');
    text = rewrite_section_pass(&text, &section, fallback_pass.map(|p| format!("{secret_key} = {p}")));

    store::write_atomic(&conf_path, &text)
}

/// 从 rclone.conf 和系统凭据库里删掉某连接的所有痕迹（删除连接时调用）
pub fn remove_remote(app: &AppHandle, id: &str) -> Result<(), String> {
    crate::credentials::delete_password(app, id);
    // 加密目录的密码也一起清掉：连接都删了，留着这把钥匙没有意义
    crate::credentials::delete_password(app, &crypt_cred_key(id));
    delete_session_conf(app, id);
    let conf_path = store::rclone_conf_path(app)?;
    let Ok(existing) = fs::read_to_string(&conf_path) else {
        return Ok(());
    };
    let section = remote_name(id);
    let crypt_section = crypt_section_name(id);
    let mut kept = Vec::new();
    let mut skipping = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let name = &trimmed[1..trimmed.len() - 1];
            skipping = name == section || name == crypt_section;
            if skipping {
                continue;
            }
        }
        if !skipping {
            kept.push(line.to_string());
        }
    }
    store::write_atomic(&conf_path, &kept.join("\n"))
}

/// 挂载命令行参数（跨平台差异集中在这里）
pub fn build_mount_args(
    app: &AppHandle,
    conn: &Connection,
    log_path: &Path,
    rc_port: u16,
) -> Result<Vec<String>, String> {
    // 密码在系统凭据库里，持久 conf 不带 pass —— 用注入过密码的会话配置
    let conf = session_conf(app, conn)?;
    let spec = remote_spec(conn);

    let mut args: Vec<String> = vec![
        "mount".into(),
        spec,
        conn.target.clone(),
        "--config".into(),
        conf.to_string_lossy().to_string(),
        "--vfs-cache-mode".into(),
        "full".into(),
        "--dir-cache-time".into(),
        "30s".into(),
        "--attr-timeout".into(),
        "5s".into(),
        "--log-file".into(),
        log_path.to_string_lossy().to_string(),
        "--log-level".into(),
        "INFO".into(),
        "--volname".into(),
        volname(conn),
        // 本机 rc 端口：界面靠它读实时吞吐/传输统计，只绑定回环地址
        "--rc".into(),
        "--rc-no-auth".into(),
        "--rc-addr".into(),
        format!("127.0.0.1:{rc_port}"),
    ];

    let cache = if conn.cache_dir.trim().is_empty() {
        store::config_dir(app)?.join("cache").join(&conn.id)
    } else {
        PathBuf::from(conn.cache_dir.trim())
    };
    let _ = fs::create_dir_all(&cache);
    args.push("--cache-dir".into());
    args.push(cache.to_string_lossy().to_string());

    if conn.protocol.is_webdav() && conn.ignore_cert {
        args.push("--no-check-certificate".into());
    }

    // 只读挂载：适合「只看不改」的资料库，能避免误删
    if conn.read_only {
        args.push("--read-only".into());
    }

    // 带宽限制：异地走 P2P / 公网时很有用，避免把上行占满
    let bw = conn.bwlimit.trim();
    if !bw.is_empty() {
        args.push("--bwlimit".into());
        args.push(bw.to_string());
    }

    // VFS 缓存上限，防止大文件把本地磁盘撑爆
    let cache_max = conn.cache_max_size.trim();
    if !cache_max.is_empty() {
        args.push("--vfs-cache-max-size".into());
        args.push(cache_max.to_string());
    }

    // 网络抖动时多试几次，比直接断开对用户友好
    args.push("--low-level-retries".into());
    args.push("10".into());
    args.push("--retries".into());
    args.push("3".into());

    // macOS + macFUSE：把卷标成「本地卷」，Finder 才会在左侧「位置」栏和桌面
    // 像真硬盘一样显示，卸载后图标自动消失。macFUSE 默认把卷标成「非本地」，
    // Finder 当成网络卷处理，很多情况下既不进侧边栏也不上桌面——只改挂载点
    // 路径（/Volumes/...）是不够的，v0.3.18/0.3.19 就是栽在这里。
    // 只给 macFUSE 加：FUSE-T 是基于 NFS 的另一套实现，不认 macFUSE 的 local 选项，
    // 传了反而可能挂载失败。local 由 macFUSE 官方标记为实验性（会生成 .Trashes），
    // 但这是让 FUSE 卷进 Finder「位置」栏的唯一开关，社区（sshfs 等）普遍在用。
    #[cfg(target_os = "macos")]
    {
        let macfuse = std::path::Path::new("/Library/Filesystems/macfuse.fs").exists();
        if macfuse {
            args.push("--option".into());
            args.push("local".into());
        }
    }

    // 自定义参数放最后：rclone 对同名 flag 取「后出现的那个」，
    // 所以用户能覆盖上面的默认值（比如把 --dir-cache-time 调大）。
    // 用户若真不想用 local（实验性选项），可在「额外参数」里自行处理。
    for extra in parse_extra_args(&conn.extra_args)? {
        args.push(extra);
    }

    #[cfg(windows)]
    {
        // 盘符必须形如 Z:
        let t = conn.target.trim();
        let bytes = t.as_bytes();
        let valid = bytes.len() == 2
            && (bytes[0] as char).is_ascii_alphabetic()
            && bytes[1] == b':';
        if !valid {
            return Err("Windows 上目标必须是盘符，例如 Z:".into());
        }
        // 挂成「网络驱动器」还是「本地磁盘」
        if conn.network_mode {
            args.push("--network-mode".into());
        }
    }

    Ok(args)
}

/// 把用户填的自定义参数切成 argv。
///
/// 规则很朴素：空白分隔，单/双引号内不切（用于带空格的取值，例如
/// `--header "X-Token: a b"`），引号没闭合直接报错。
fn split_args(raw: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has = false;
    for ch in raw.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
                has = true;
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    has = true;
                }
                c if c.is_whitespace() => {
                    if has {
                        out.push(std::mem::take(&mut cur));
                        has = false;
                    }
                }
                c => {
                    cur.push(c);
                    has = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err("自定义 rclone 参数里的引号没有闭合".into());
    }
    if has {
        out.push(cur);
    }
    Ok(out)
}

/// 这几个参数由管理器自己控制（配置文件位置、rc 端口、进程形态、日志文件），
/// 混进自定义参数里会让应用失去对挂载进程的管理，直接拒绝。
const RESERVED_ARGS: [&str; 8] = [
    "--config",
    "--rc",
    "--rc-addr",
    "--rc-no-auth",
    "--daemon",
    "--log-file",
    "--volname",
    "--help",
];

/// 解析并校验每连接的自定义 rclone 参数。
/// 允许 `--flag value` 与 `--flag=value` 两种写法，禁止裸词（会被 rclone 当成位置参数）。
pub fn parse_extra_args(raw: &str) -> Result<Vec<String>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let tokens = split_args(raw)?;
    let mut out: Vec<String> = Vec::new();
    let mut expect_value = false;
    for t in tokens {
        let is_flag = t.starts_with('-');
        if !is_flag && !expect_value {
            return Err(format!(
                "「{t}」不是合法参数：参数要以 -- 开头，或紧跟在参数名后面作为取值"
            ));
        }
        if is_flag {
            let name = t.split('=').next().unwrap_or("").to_ascii_lowercase();
            if RESERVED_ARGS.contains(&name.as_str()) {
                return Err(format!("{t} 由管理器控制，不能写进自定义参数"));
            }
            expect_value = !t.contains('=') && t.len() > 2;
        } else {
            expect_value = false;
        }
        out.push(t);
    }
    Ok(out)
}

/// Windows 上「哪些盘符已被系统分配」的位图（bit0 = A:，bit1 = B: …）。
///
/// 必须用 `GetLogicalDrives()` 而不是 `Path::exists("X:\\")`：
/// - **空光驱**没有介质，`exists` 返回 false，但盘符确实被占着，挂上去必失败；
/// - **断连的网络驱动器**（映射盘）`exists` 也可能返回 false，同样占着盘符；
/// - `SUBST` 出来的虚拟盘、加密盘软件挂的盘也可能读不到根目录。
#[cfg(windows)]
fn logical_drives() -> u32 {
    extern "system" {
        fn GetLogicalDrives() -> u32;
    }
    unsafe { GetLogicalDrives() }
}

/// 目标位置（盘符/挂载点）是否已经被系统占用。
/// Windows 上查盘符位图；类 Unix 上「目录存在且非空」算占用。
pub fn target_taken(target: &str) -> bool {
    let t = target.trim();
    if t.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        // 形如 "Z:" / "Z:\" → 查位图；其它（UNC 路径、普通目录）退回存在性判断
        let mut chars = t.chars();
        let letter = chars.next().unwrap_or(' ');
        let is_drive = chars.next() == Some(':')
            && letter.is_ascii_alphabetic()
            && t[2..].trim_start_matches(['\\', '/']).is_empty();
        if is_drive {
            let idx = (letter.to_ascii_uppercase() as u8 - b'A') as u32;
            return logical_drives() & (1 << idx) != 0;
        }
        std::path::Path::new(t).exists()
    }
    #[cfg(not(windows))]
    {
        match std::fs::read_dir(t) {
            Ok(mut it) => it.next().is_some(),
            Err(_) => false,
        }
    }
}

/// 读远程容量：`rclone about --json` 返回 `{total, used, free}`（字节）。
///
/// 不是所有后端都支持（FTP 多数不支持、WebDAV 要看服务端是否上报配额），
/// 不支持时会报 `about not supported`，由界面隐藏容量条而不是报错。
pub fn about(app: &AppHandle, conn: &Connection, timeout_secs: u64) -> Result<(u64, u64, u64), String> {
    let rclone = find_rclone(app).ok_or_else(|| "未找到 rclone".to_string())?;
    let conf = session_conf(app, conn)?;
    let spec = remote_spec(conn);
    let out = command_for(&rclone)
        .arg("about")
        .arg(&spec)
        .arg("--json")
        .arg("--config")
        .arg(conf.to_string_lossy().to_string())
        .arg("--timeout")
        .arg(format!("{timeout_secs}s"))
        .arg("--contimeout")
        .arg(format!("{timeout_secs}s"))
        .arg("--retries")
        .arg("1")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("执行 rclone about 失败：{e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err
            .lines()
            .filter(|l| !l.trim().is_empty())
            .last()
            .unwrap_or("")
            .trim()
            .to_string();
        return Err(if line.is_empty() {
            "该服务不支持查询容量".into()
        } else {
            line.chars().take(200).collect()
        });
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("解析容量数据失败：{e}"))?;
    let num = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    let (total, used, free) = (num("total"), num("used"), num("free"));
    if total == 0 && used == 0 && free == 0 {
        return Err("该服务不支持查询容量".into());
    }
    Ok((total, used, free))
}

/// 卷标：有分组时显示成 `[工作] NAS`，资源管理器按名称排序时同组磁盘自然相邻。
/// 注意：卷名在挂载那一刻定死，改组名/名称后要重新挂载才会刷新。
fn volname(conn: &Connection) -> String {
    let g = conn.group.trim();
    let n = conn.name.trim();
    if g.is_empty() {
        n.to_string()
    } else {
        format!("[{g}] {n}")
    }
}

/// 读系统代理设置。Windows 读「Internet 选项」注册表；类 Unix 读环境变量。
pub fn system_proxy_url() -> Option<String> {
    #[cfg(windows)]
    {
        use winreg::enums::*;
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let ok = hkcu
            .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings")
            .ok()?;
        let enabled: u32 = ok.get_value("ProxyEnable").ok()?;
        if enabled != 1 {
            return None;
        }
        let server: String = ok.get_value("ProxyServer").ok()?;
        let server = server.trim().to_string();
        if server.is_empty() {
            return None;
        }
        // 可能是 "127.0.0.1:7890"，也可能是 "http=...;https=..." 的分段写法
        if server.contains('=') {
            let https = server
                .split(';')
                .find_map(|p| {
                    let (k, v) = p.split_once('=')?;
                    k.trim().eq_ignore_ascii_case("https").then(|| v.trim().to_string())
                })
                .or_else(|| {
                    server.split(';').find_map(|p| {
                        let (k, v) = p.split_once('=')?;
                        k.trim().eq_ignore_ascii_case("http").then(|| v.trim().to_string())
                    })
                })?;
            return Some(format!("http://{https}"));
        }
        if server.contains("://") {
            Some(server)
        } else {
            Some(format!("http://{server}"))
        }
    }
    #[cfg(not(windows))]
    {
        for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
            if let Ok(v) = std::env::var(key) {
                let v = v.trim().to_string();
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        None
    }
}

/// 给子进程注入代理环境变量：手动填写的 proxy 优先，其次按开关走系统代理。
/// 无论如何都把回环地址排除掉，避免本机 rc 端口的统计请求被代理截走。
fn apply_proxy_env(cmd: &mut Command, conn: &Connection) {
    let proxy = if !conn.proxy.trim().is_empty() {
        Some(conn.proxy.trim().to_string())
    } else if conn.use_system_proxy {
        system_proxy_url()
    } else {
        None
    };
    if let Some(p) = proxy {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            cmd.env(key, &p);
        }
        cmd.env("NO_PROXY", "localhost,127.0.0.1,::1");
        cmd.env("no_proxy", "localhost,127.0.0.1,::1");
    }
}

/// 启动挂载进程（不阻塞 UI）
pub fn spawn_mount(
    app: &AppHandle,
    conn: &Connection,
    log_path: &Path,
    rc_port: u16,
) -> Result<Child, String> {
    let rclone = require_rclone(app)?;
    let args = build_mount_args(app, conn, log_path, rc_port)?;

    let mut cmd = command_for(&rclone);
    cmd.args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null());

    // 代理：rclone 读标准的环境变量（手动填写优先，其次系统代理）
    apply_proxy_env(&mut cmd, conn);

    // 类 Unix 上脱离父进程，避免应用退出时把挂载一起带走
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.spawn().map_err(|e| {
        format!(
            "启动 rclone 挂载失败：{e}\n命令：{} {}",
            rclone.display(),
            args.join(" ")
        )
    })
}

/// 卸载：类 Unix 走 fusermount，Windows 直接结束进程
pub fn unmount(child: &mut Child, target: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        let _ = Command::new("fusermount")
            .arg("-u")
            .arg(target)
            .status()
            .or_else(|_| Command::new("umount").arg(target).status());
    }
    #[cfg(not(unix))]
    let _ = target;

    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

/// 从 rclone.conf 里取回某个连接的明文密码（供"测试连接"复用已保存的密码）。
/// rclone 的 obscure 是可逆混淆，用 `rclone reveal` 还原。
pub fn reveal_password(app: &AppHandle, id: &str) -> Option<String> {
    let obscured = raw_password(app, id)?;
    let rclone = find_rclone(app)?;
    let out = command_for(&rclone)
        .arg("reveal")
        .arg(&obscured)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// 取出该连接已混淆的密码原文（导出配置时随连接一起带走，
/// 明文密码永远不会出现在导出文件里）。
/// 主来源是系统凭据库；conf 里还有旧密码（Linux 兜底 / 未迁移）时读 conf。
pub fn raw_password(app: &AppHandle, id: &str) -> Option<String> {
    if let Some(p) = crate::credentials::get_password(app, id) {
        return Some(p);
    }
    let conf_path = store::rclone_conf_path(app).ok()?;
    let text = fs::read_to_string(conf_path).ok()?;
    let section = remote_name(id);

    let mut in_section = false;
    let mut obscured: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_section = &trimmed[1..trimmed.len() - 1] == section;
            continue;
        }
        if in_section {
            for key in ["pass =", "secret_access_key ="] {
                if let Some(rest) = trimmed.strip_prefix(key) {
                    let v = rest.trim();
                    if !v.is_empty() {
                        obscured = Some(v.to_string());
                    }
                }
            }
            if obscured.is_some() {
                break;
            }
        }
    }
    obscured
}

/// 导出配置用：取加密目录的密码（同样是 obscure 后的串，凭据库优先）。
/// 没有就返回 `None`——调用方据此决定要不要往导出文本里补 crypt 段。
pub fn raw_crypt_password(app: &AppHandle, id: &str) -> Option<String> {
    let cred = crypt_cred_key(id);
    if let Some(p) = crate::credentials::get_password(app, &cred) {
        return Some(p);
    }
    let conf_path = store::rclone_conf_path(app).ok()?;
    let text = fs::read_to_string(conf_path).ok()?;
    section_value(&text, &crypt_section_name(id), &["password"])
}

/// 读取 rclone 版本号（取 `rclone version` 第一行里的 vX.Y.Z）
pub fn version_of(rclone: &Path) -> String {
    command_for(rclone)
        .arg("version")
        .output()
        .ok()
        .map(|o| {
            let first = String::from_utf8_lossy(&o.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            first
                .split_whitespace()
                .find(|w| w.starts_with('v'))
                .unwrap_or("")
                .trim_start_matches('v')
                .to_string()
        })
        .unwrap_or_default()
}

/// 读取日志尾部，供 UI 展示真实错误
pub fn tail_log(path: &Path, max_lines: usize) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// 完整探测：真实列一次根目录，返回**微秒**（含 rclone 进程启动开销）。
///
/// 用 `rclone lsd --max-depth 1` 而不是 ping：走的是真实协议栈，
/// 能同时反映「网络慢」和「认证被拒 / 服务端异常」两种情况。
///
/// **注意碰盘**：lsd 会让 NAS 读一次目录元数据，会把休眠中的硬盘唤醒。
/// 有休眠需求的连接请在表单里把「探测方式」改成轻量或仅进程。
pub fn probe_latency(app: &AppHandle, conn: &Connection, timeout_secs: u64) -> Result<u64, String> {
    let rclone = find_rclone(app).ok_or_else(|| "未找到 rclone".to_string())?;
    let conf = session_conf(app, conn)?;
    let spec = remote_spec(conn);

    let mut cmd = command_for(&rclone);
    // 只看根目录这一层就够了。注意 --max-depth 0 在 rclone 里表示「不限深度」，
    // 会递归遍历整棵树（几万个目录），几十秒都跑不完，必然被判超时。
    cmd.arg("lsd")
        .arg(&spec)
        .arg("--max-depth")
        .arg("1")
        .arg("--config")
        .arg(conf.to_string_lossy().to_string())
        .arg("--timeout")
        .arg(format!("{timeout_secs}s"))
        .arg("--contimeout")
        .arg(format!("{timeout_secs}s"))
        .arg("--retries")
        .arg("1")
        .arg("--low-level-retries")
        .arg("1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());

    // 自签证书的场景下挂载能连（挂了 --no-check-certificate），探测也得跟上，否则永远报失败
    if conn.protocol.is_webdav() && conn.ignore_cert {
        cmd.arg("--no-check-certificate");
    }

    apply_proxy_env(&mut cmd, conn);

    let started = std::time::Instant::now();
    let mut child = cmd.spawn().map_err(|e| format!("探测失败：{e}"))?;
    let deadline = std::time::Duration::from_secs(timeout_secs + 2);

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(started.elapsed().as_micros() as u64);
                }
                let mut buf = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = err.read_to_string(&mut buf);
                }
                let line = buf
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("探测失败")
                    .trim()
                    .to_string();
                return Err(line);
            }
            Ok(None) => {
                if started.elapsed() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("探测超时".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(120));
            }
            Err(e) => return Err(format!("探测失败：{e}")),
        }
    }
}

/// 轻量探测：只做一次 TCP 握手，不发起任何文件系统请求。
/// 完全不碰盘，NAS 硬盘可以安心休眠；代价是测不出「服务活着但文件层异常」的情况。
///
/// 返回值单位是**微秒**：局域网握手本来就在 1ms 以内，用毫秒取整会永远显示 1，
/// 看不出任何波动，所以这里保留微秒精度，由界面决定怎么展示。
///
/// 注意语义：这个数字只是 TCP 三次握手的往返时间（相当于 ping 端口），
/// **不代表**一次目录读写要多久——后者要读元数据，通常是个位数到几十毫秒。
pub fn tcp_probe(conn: &Connection, timeout_secs: u64) -> Result<u64, String> {
    use std::net::{SocketAddr, TcpStream, ToSocketAddrs};

    // WebDAV 允许直接填完整 URL，取里面的主机；其余协议 host 就是主机名/IP
    let mut host = conn.host.trim().to_string();
    if let Some(pos) = host.find("://") {
        host = host[pos + 3..].to_string();
    }
    let host = host.split('/').next().unwrap_or("").trim_end_matches('/');
    if host.is_empty() {
        return Err("未配置服务器地址".into());
    }
    let port = if conn.port == 0 { 80 } else { conn.port };

    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("域名解析失败：{e}"))?
        .collect();
    if addrs.is_empty() {
        return Err("域名解析失败：没有可用地址".into());
    }

    let timeout = std::time::Duration::from_secs(timeout_secs.max(1));
    let started = std::time::Instant::now();
    let mut last_err = String::new();
    for addr in &addrs {
        // IPv6 回环不该走外网代理，TcpStream 本来就不经代理，这里保持直连即可
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(_) => return Ok(started.elapsed().as_micros() as u64),
            Err(e) => last_err = format!("{addr}：{e}"),
        }
    }
    Err(format!("端口 {port} 连不上（{last_err}）"))
}

/// 调本机 rclone 的 rc 接口读统计（只读、2 秒超时，失败就当作没有数据）。
/// 走 127.0.0.1 回环，不算外网流量，开销可以忽略。
pub fn rc_call(port: u16, endpoint: &str) -> Option<serde_json::Value> {
    if port == 0 {
        return None;
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .no_proxy()
        .build()
        .ok()?;
    let url = format!("http://127.0.0.1:{port}/{endpoint}");
    // 手动解析：reqwest 的 json feature 没开，直接用 serde_json 读文本更省依赖
    let body = client
        .post(&url)
        .send()
        .ok()?
        .error_for_status()
        .ok()?
        .text()
        .ok()?;
    serde_json::from_str::<serde_json::Value>(&body).ok()
}
