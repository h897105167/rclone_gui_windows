//! 插件宿主侧实现：内置插件释放 / 安装 / 卸载，以及通用设置面板的合成。
//!
//! # 插件包格式（v2）
//!
//! ```text
//! <插件目录>/
//!   config.json     id / name / version / entry / tags / plugin_setting / capabilities
//!   check.sha256    目录内每个文件一行 `<sha256>  <相对路径>`（安装时逐条校验）
//!   main.wasm       入口脚本（WASI，stdin 收一个 JSON、stdout 回一个 JSON）
//! ```
//!
//! 「内置」只表示**随软件一起安装到用户电脑**，与用户自己装的插件在磁盘上完全同构，
//! 因此同样可以卸载。卸载后在本程序的 `plugin_removed` 里留一条"墓碑"，
//! 下次启动不再自动释放；用户点「恢复内置」时删掉墓碑并重新释放。
//!
//! # 面板协议
//!
//! 宿主向插件发 `{"action": "...", "form": {...}, "live": {...}}`，
//! 插件回 `{"id":1,"ops":[...],"result":{"status":200,"body":{...}}}`，`body` 支持：
//!
//! | 字段 | 含义 |
//! |------|------|
//! | `values` | 写回表单并落 kv（例如选完文件后的路径） |
//! | `checks` | 校验清单 `[{label,value,ok}]` |
//! | `status` / `lamp` | 状态行文本与指示灯（`ok` / `warn` / `err`） |
//! | `hints` | 按控件 key 覆盖提示文字（正文以 `⚠` 开头则用警告色） |
//! | `enabled` | 按控件 key 覆盖可用性 |
//! | `progress` | 0..100；负数为不确定进度 |
//! | `toast` | `{level,message}`：完成后立刻弹一条提示 |
//! | `rc` | `{url,user,pass,connect}`：告诉宿主该连到哪个 rclone 端点 |
//!
//! 动作（`action`）由 `config.json` 中 `kind: "action"` 控件的 `key` 决定，宿主不解释语义。

use crate::config;
use crate::kv::KvStore;
use crate::{caps, Ctx, PanelBtn, PanelRow, PluginRow};
use anyhow::{anyhow, bail, Context, Result};
use plugin_host::config::{ControlKind, FieldKind, PluginConfig, PluginSetting, CONFIG_JSON};
use plugin_host::{bundle, Allowed, CapProvider};
use serde_json::{json, Map, Value};
use slint::{ComponentHandle as _, Model, ModelRc, SharedString, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// 插件根目录（用户插件与内置插件都装在这里，二者同构）。
pub fn plugins_dir() -> PathBuf {
    config::data_dir().join("plugins")
}

/// 应用自身版本（用于 `min_gui_version` 校验）。
pub fn gui_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// 随软件分发的内置插件目录（`<exe>/assets/plugins`）。
pub fn builtin_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.join("assets").join("plugins");
    dir.is_dir().then_some(dir)
}

/// 内置插件 id 列表（读目录里每个子包的 config.json）。
pub fn builtin_ids() -> Vec<String> {
    let Some(root) = builtin_root() else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || !dir.join(CONFIG_JSON).is_file() {
            continue;
        }
        if let Some(cfg) = bundle::read_config_lenient(&dir) {
            out.push(cfg.id);
        }
    }
    out.sort();
    out
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)
                .with_context(|| rcgui_i18n::f("复制失败: {}", &[&(from.display())]))?;
        }
    }
    Ok(())
}

/// 首次运行（或用户点「恢复内置」）时把内置插件释放到插件目录。
///
/// 被用户卸载过的内置插件留了墓碑，这里**不会**复活它。
/// 返回本次实际释放的插件 id。
pub fn ensure_builtin(ctx: &Arc<Ctx>) -> Vec<String> {
    let Some(root) = builtin_root() else {
        return Vec::new();
    };
    let removed = ctx
        .cfg
        .lock()
        .map(|c| c.plugin_removed.clone())
        .unwrap_or_default();
    let dest_root = plugins_dir();
    let mut installed = Vec::new();
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    for entry in rd.flatten() {
        let src = entry.path();
        if !src.is_dir() || !src.join(CONFIG_JSON).is_file() {
            continue;
        }
        let Some(cfg) = bundle::read_config_lenient(&src) else {
            continue;
        };
        if removed.iter().any(|r| r == &cfg.id) {
            continue; // 用户卸载过，尊重选择
        }
        let dest = dest_root.join(plugin_host::config::sanitize_dir_name(&cfg.id));
        // 已安装且版本不低于内置版本 → 不覆盖（用户可能升级过）
        if let Some(cur) = bundle::read_config_lenient(&dest) {
            if !plugin_host::package::is_newer(&cfg.version, &cur.version) {
                continue;
            }
        }
        let first_time = !dest.exists();
        if let Err(e) = copy_dir(&src, &dest) {
            eprintln!("释放内置插件 {} 失败: {e:#}", cfg.id);
            continue;
        }
        // 用户卸载过、现在又装了回来：把当时备份的设置放回原位（已有则不覆盖）。
        restore_kv_backup(&dest_root, &cfg.id);
        // 迁移：旧版本体把 imagehost 释放成**单文件** `plugins/imagehost.wasm`，
        // 而插件资产现在一律是目录包。同一个 id 同时存在文件与目录时扫描会列出两张
        // 卡片（各自还有一份启用记录），所以在装包成功后删掉那个旧文件。
        // 插件数据在 `plugins/<id>/kv.json`，不受影响。
        let legacy = dest_root.join(format!(
            "{}.wasm",
            plugin_host::config::sanitize_dir_name(&cfg.id)
        ));
        if legacy.is_file() {
            let _ = std::fs::remove_file(&legacy);
            eprintln!("已迁移旧版单文件插件: {}", legacy.display());
        }
        // 首次释放的内置插件默认启用：它们替代的是旧版里「恒开」的内置功能，
        // 默认关掉会让升级后的用户莫名其妙地失去原来的能力。
        // （用户手动停用过的不会被覆盖 —— 那条记录已经存在。）
        if first_time {
            if let Ok(mut c) = ctx.cfg.lock() {
                if !c.plugin_enabled.contains_key(&cfg.id) {
                    c.plugin_enabled.insert(cfg.id.clone(), true);
                    let _ = config::save(&c);
                }
            }
        }
        installed.push(cfg.id);
    }
    installed
}

/// 恢复被卸载的随程序插件：清墓碑 + 重新释放。
///
/// 从 exe 同级插件资产目录 `assets/plugins/<包>/` 复制回用户插件目录。
/// 插件资产现在来自各插件自己的 Release（`scripts/fetch_plugins.ps1` 按
/// `plugins/manifest.json` 下载并校验），本体不再内嵌任何插件，这里也就没有 id 特例。
pub fn restore_builtin(ctx: &Arc<Ctx>, id: &str) -> Result<()> {
    {
        let mut cfg = ctx.cfg.lock().unwrap();
        cfg.plugin_removed.retain(|r| r != id);
        cfg.plugin_enabled.insert(id.to_string(), true);
        let _ = config::save(&cfg);
    }
    let root = builtin_root()
        .ok_or_else(|| anyhow!("{}", rcgui_i18n::t("找不到内置插件目录（assets/plugins）")))?;
    let mut found = None;
    if let Ok(rd) = std::fs::read_dir(&root) {
        for entry in rd.flatten() {
            let dir = entry.path();
            if let Some(c) = bundle::read_config_lenient(&dir) {
                if c.id == id {
                    found = Some(dir);
                    break;
                }
            }
        }
    }
    let src =
        found.ok_or_else(|| anyhow!("{}", rcgui_i18n::f("内置插件 {} 不在安装包里", &[&(id)])))?;
    let dest = plugins_dir().join(plugin_host::config::sanitize_dir_name(id));
    if dest.exists() {
        // 重新释放本体要删掉旧目录，而用户的设置就住在里面：先备份，装完再放回去。
        backup_kv_file(&plugins_dir(), id);
        std::fs::remove_dir_all(&dest).ok();
    }
    copy_dir(&src, &dest)?;
    restore_kv_backup(&plugins_dir(), id);
    Ok(())
}

/// 卸载插件：删插件本体（目录或单文件 .wasm）+ 该插件的 kv 数据 + 清启用记录。
///
/// kv 数据（`plugins/<id>/kv.json`，插件自己的设置）删之前会先备份到
/// `plugins/_removed/<id>/`，重装时由 [`restore_kv_backup`] 放回原位 ——
/// 否则用户卸载一次插件，站点地址和令牌就没了，只能重新要一遍。
///
/// `path` 是 [`Row::path`] —— 插件在磁盘上的**真实位置**。不能用 id 反推：
/// - 新格式插件是 `plugins/<id>/` 目录；
/// - 单文件插件是 `plugins/<id>.wasm`，而 `plugins/<id>/` 是**它的 kv 目录**，
///   按 id 反推会只删掉 kv、把 wasm 留下来（看起来「卸载了但插件还在」）。
///
/// 随程序发布的插件（`assets/plugins/` 里列出的每一个）额外写墓碑，避免下次启动被
/// `ensure_builtin` 又释放回来。
pub fn uninstall(ctx: &Arc<Ctx>, id: &str, path: &str) -> Result<PathBuf> {
    let removed = remove_plugin_files(Path::new(path), &plugins_dir(), id)?;
    {
        let mut cfg = ctx.cfg.lock().unwrap();
        cfg.plugin_enabled.remove(id);
        if ships_with_app(id) && !cfg.plugin_removed.iter().any(|r| r == id) {
            cfg.plugin_removed.push(id.to_string());
        }
        let _ = config::save(&cfg);
    }
    Ok(removed)
}

/// 只做文件系统那部分：删插件本体 + 它的 kv 目录。抽出来是为了能单测
/// （[`uninstall`] 还要动 `Ctx` 里的配置，测试里不好造）。
fn remove_plugin_files(path: &Path, plugins_root: &Path, id: &str) -> Result<PathBuf> {
    // 备份赶在任何删除之前：目录格式插件的本体和它的 kv.json 是同一个目录。
    backup_kv_file(plugins_root, id);
    let removed = if path.is_dir() {
        plugin_host::bundle::uninstall(path)?
    } else if path.is_file() {
        std::fs::remove_file(path).map_err(|e| {
            anyhow!(
                "{}",
                rcgui_i18n::f("删除 {} 失败: {}", &[&(path.display()), &(e)])
            )
        })?;
        path.to_path_buf()
    } else {
        // 路径已不存在：按目录再试一次，仍不行就报错（不要静默成功）
        plugin_host::bundle::uninstall(
            &plugins_root.join(plugin_host::config::sanitize_dir_name(id)),
        )?
    };
    // 单文件插件的 kv 目录与 wasm 同名，删完本体要顺手清掉
    let kv_dir = plugins_root.join(plugin_host::config::sanitize_dir_name(id));
    if kv_dir.is_dir() && !removed.starts_with(&kv_dir) {
        std::fs::remove_dir_all(&kv_dir).ok();
    }
    Ok(removed)
}

/// 插件设置（`kv.json`）的备份目录。卸载前把文件放到这里，装回来时再取回。
fn removed_kv_dir(plugins_root: &Path, id: &str) -> PathBuf {
    plugins_root
        .join("_removed")
        .join(plugin_host::config::sanitize_dir_name(id))
}

/// 卸载前备份插件的 `kv.json`，返回备份文件路径；没有设置可备份时返回 `None`。
///
/// 插件设置和插件本体在同一个目录（`plugins/<id>/kv.json`），删本体就把设置带走。
/// K-Vault 的站点地址、令牌、导入记录全在那份文件里，重装等于从零开始配一遍，
/// 所以要在任何删除动作之前先留一份。
fn backup_kv_file(plugins_root: &Path, id: &str) -> Option<PathBuf> {
    let src = plugins_root
        .join(plugin_host::config::sanitize_dir_name(id))
        .join("kv.json");
    if !src.is_file() {
        return None;
    }
    let dest_dir = removed_kv_dir(plugins_root, id);
    std::fs::create_dir_all(&dest_dir).ok()?;
    let dest = dest_dir.join("kv.json");
    std::fs::copy(&src, &dest).ok()?;
    Some(dest)
}

/// 装回插件后把备份的设置放回原位。
///
/// 只补空位：目标位置已经有 `kv.json` 就什么都不做 —— 那可能是用户重装后在插件页
/// 重新填过的值，用旧备份盖掉等于让他再填一次。备份文件本身保留，不做删除：
/// 本次恢复失败（磁盘满、权限）时下次启动还能再试一次。
fn restore_kv_backup(plugins_root: &Path, id: &str) {
    let dir = plugins_root.join(plugin_host::config::sanitize_dir_name(id));
    if dir.join("kv.json").exists() {
        return;
    }
    let backup = removed_kv_dir(plugins_root, id).join("kv.json");
    if !backup.is_file() {
        return;
    }
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = std::fs::copy(&backup, dir.join("kv.json"));
}

/// 装完一个包之后，把它卸载时备份的设置放回原位。
///
/// 三个装包入口（插件商店下载、选 zip、选文件夹）都要调：用户卸载过 K-Vault，
/// 重装之后站点地址和令牌应该还在，不然等于让他从头配一遍。
/// 只补空位（见 [`restore_kv_backup`]）：新包自带 `kv.json`、或插件已经建了新设置，
/// 都不会被旧备份覆盖。`Kept`（版本没变、磁盘上一个字节都没动）也照样调一次，
/// 那次调用里恢复函数只会走「目标已存在 → 直接返回」这条路。
pub fn restore_backup_after_install(outcome: &plugin_host::package::InstallOutcome) {
    restore_backup_after_install_in(&plugins_dir(), outcome);
}

/// 同 [`restore_backup_after_install`]，插件根目录由调用方给（测试用）。
fn restore_backup_after_install_in(
    plugins_root: &Path,
    outcome: &plugin_host::package::InstallOutcome,
) {
    let id = match outcome {
        plugin_host::package::InstallOutcome::Added { id, .. }
        | plugin_host::package::InstallOutcome::Upgraded { id, .. }
        | plugin_host::package::InstallOutcome::Kept { id, .. } => id,
    };
    restore_kv_backup(plugins_root, id);
}

/// 这个 id 是不是「随程序一起发」的（卸载后需要墓碑，否则会被自动释放回来）。
///
/// 判定完全由插件资产目录（`assets/plugins/`）决定：那里有同 id 的包就是随程序发布的。
pub fn ships_with_app(id: &str) -> bool {
    builtin_ids().iter().any(|b| b == id)
}

/// 已被卸载、仍可从安装包里恢复的内置插件：`(id, name, version)`。
///
/// 为什么需要它：卸载后插件卡片会从列表消失，卡片里的「恢复内置」按钮也就跟着
/// 消失，用户将再无入口把内置插件找回来。插件页顶部据此渲染一行「恢复内置」。
/// 判定条件同时要求「有墓碑」与「安装包里确实还带着这个包」，避免列出恢复不了的条目。
pub fn removed_builtins(ctx: &Arc<Ctx>) -> Vec<(String, String, String)> {
    let removed = ctx
        .cfg
        .lock()
        .map(|c| c.plugin_removed.clone())
        .unwrap_or_default();
    if removed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(root) = builtin_root() {
        if let Ok(rd) = std::fs::read_dir(&root) {
            for entry in rd.flatten() {
                let dir = entry.path();
                let Some(cfg) = bundle::read_config_lenient(&dir) else {
                    continue;
                };
                if !removed.iter().any(|r| r == &cfg.id) {
                    continue;
                }
                out.push((cfg.id.clone(), cfg.name.clone(), cfg.version.clone()));
            }
        }
    }
    // 已不需要任何 id 特例：所有随程序发布的插件都在 assets/plugins/ 里，
    // 上面那次扫描就能列出它们的名字与版本。
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

// ---------------- 来源记录 ----------------

/// 商店安装时写在插件目录里的来源文件。
///
/// 放在插件目录内（而不是应用配置里）是因为它描述的是"这个包装的是哪一份"，
/// 随目录一起被删掉才不会留下指向已卸载插件的陈旧记录。校验清单
/// `check.sha256` 只要求列出的文件存在且一致，不禁止多余文件，所以加这一个
/// 文件不会让插件变成"校验失败"。
pub const ORIGIN_FILE: &str = "origin.json";

/// 记录插件来源。`source` 取 `"store"` / `"local"` / `"builtin"`。
///
/// 写失败只影响导出时的来源标注（那时会退化成按目录推断），不打断安装。
pub fn write_origin(dir: &Path, source: &str, url: &str, sha256: &str) {
    let body = json!({ "source": source, "url": url, "sha256": sha256 });
    let _ = std::fs::write(
        dir.join(ORIGIN_FILE),
        serde_json::to_vec_pretty(&body).unwrap_or_default(),
    );
}

/// 插件来源。读不到或读坏时三个字段都是空串，调用方据此回退到按目录推断。
#[derive(Default)]
struct Origin {
    source: String,
    url: String,
    sha256: String,
}

fn read_origin(dir: &Path) -> Origin {
    let Ok(raw) = std::fs::read(dir.join(ORIGIN_FILE)) else {
        return Origin::default();
    };
    let Ok(v) = serde_json::from_slice::<Value>(&raw) else {
        return Origin::default();
    };
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    Origin {
        source: get("source"),
        url: get("url"),
        sha256: get("sha256"),
    }
}

/// 导出 `rcgui.conf` 用的插件清单：装了什么、什么版本、从哪来、是否启用、它自己的设置。
///
/// 只写身份与设置，**不写二进制**：导入端按 `source` / `url` / `sha256` 重新安装，
/// 装不上就跳过并告诉用户，而不是把一个看不见的旧 wasm 塞回磁盘。
/// `settings` 里可能有凭据，是否真正写出由 `include_secrets` 决定，这里原样交出去。
pub fn bundle_refs(ctx: &Arc<Ctx>) -> Vec<rcgui_profile::PluginRef> {
    let enabled_map = ctx
        .cfg
        .lock()
        .map(|c| c.plugin_enabled.clone())
        .unwrap_or_default();
    let builtin = builtin_ids();
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(plugins_dir()) else {
        return out;
    };
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || plugin_host::config::ConfigFileNames::detect(&dir).is_none() {
            continue;
        }
        let Some(cfg) = bundle::read_config_lenient(&dir) else {
            continue;
        };
        let id = cfg.id.clone();
        let origin = read_origin(&dir);
        // 没有来源记录的老插件只能按"是否随程序发布"推断，剩下的都算本地安装。
        let source = if origin.source.is_empty() {
            if builtin.iter().any(|b| *b == id) {
                "builtin"
            } else {
                "local"
            }
        } else {
            origin.source.as_str()
        };
        let mut settings = ctx.store.get_all(&id);
        if let Some(o) = settings.as_object_mut() {
            // `_state` 是插件自己写的过程状态（进度、上次校验结果），换台机器没意义。
            o.remove("_state");
        }
        out.push(rcgui_profile::PluginRef {
            id: id.clone(),
            name: cfg.name.clone(),
            version: cfg.version.clone(),
            source: source.to_string(),
            url: origin.url,
            sha256: origin.sha256,
            enabled: enabled_map.get(&id).copied().unwrap_or(false),
            settings: settings.as_object().cloned().unwrap_or_default(),
            secret_keys: declared_secret_keys(&cfg),
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// 插件 manifest 里声明为密码字段的键名（小写），交给导出侧做凭据剥离。
///
/// 键名本身不像凭据的字段（imagehost 的 `short_key` 就属于这种）只能靠这份声明认出来，
/// 所以它必须以插件包为准，而不是靠 `is_secret_key` 猜。
fn declared_secret_keys(cfg: &plugin_host::config::PluginConfig) -> Vec<String> {
    let mut keys: Vec<String> = cfg
        .plugin_setting
        .controls
        .iter()
        .filter(|c| c.field.eq_ignore_ascii_case("password"))
        .map(|c| c.key.to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// 把 `src` 合并进 `dst`：两边都是对象就逐键递归，其余情况用 `src` 覆盖。
///
/// null 与空字符串不覆盖，和 [`is_empty_value`] 保持同一套判断：导入端分不清
/// 「文件里没这一项」和「这一项是空的」，而让用户的旧凭据活下来比让文件忠实更重要。
fn merge_objects(dst: &mut Value, src: &Value) {
    match (dst, src) {
        (Value::Object(d), Value::Object(s)) => {
            for (k, v) in s {
                if k == "_state" || is_empty_value(v) {
                    continue;
                }
                match (d.get_mut(k), v) {
                    (Some(slot), v) if slot.is_object() && v.is_object() => merge_objects(slot, v),
                    _ => {
                        d.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (d, s) => *d = s.clone(),
    }
}

/// 把导入包里的插件设置写回各自的 `kv.json`，返回真正改过的插件 id。
///
/// 只写包里确实带了的键，绝不删除本机多出来的键：包可能是脱敏导出（凭据键已经
/// 被剥掉），拿它整体覆盖会让用户本机还能用的 token 消失。空字符串和 null 也跳过，
/// 因为"文件里没写"和"写了个空值"在导入端无法区分，而两者的代价不对称。
/// 对象值（插件表单就是 `{"form":{…}}` 这种形状）逐键合并，缺的键保留本机值。
pub fn apply_imported_settings(store: &KvStore, refs: &[rcgui_profile::PluginRef]) -> Vec<String> {
    let mut touched = Vec::new();
    for p in refs {
        if p.settings.is_empty() {
            continue;
        }
        let mut local = store.get_all(&p.id);
        let mut changed = false;
        for (k, v) in &p.settings {
            // `_state` 是插件自己的过程状态（导出时已剔除）；旧包里若残留也不要恢复。
            if k == "_state" || is_empty_value(v) {
                continue;
            }
            let value = match local.get(k) {
                Some(Value::Object(existing)) if v.is_object() => {
                    let mut merged = Value::Object(existing.clone());
                    merge_objects(&mut merged, v);
                    merged
                }
                _ => v.clone(),
            };
            match store.set(&p.id, k, value.clone()) {
                Ok(()) => {
                    changed = true;
                    if let Some(o) = local.as_object_mut() {
                        o.insert(k.clone(), value);
                    }
                }
                Err(e) => crate::logging::event(
                    "error",
                    "plugin",
                    &format!("import settings {}/{} failed: {e:#}", p.id, k),
                ),
            }
        }
        if changed {
            // 磁盘上的 kv.json 已经变了，内存里的旧值必须丢掉，
            // 否则设置页和插件面板还显示导入前的内容。
            store.invalidate(&p.id);
            touched.push(p.id.clone());
        }
    }
    touched.sort();
    touched
}

fn is_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

// ---------------- 列表 ----------------

/// 一行插件信息（纯 Rust 数据，便于在异步任务间传递；UI 侧再转成 `PluginRow`）。
#[derive(Clone, Default)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub version: String,
    pub desc: String,
    pub loaded: bool,
    pub enabled: bool,
    pub kind: String,
    pub author: String,
    pub entry: String,
    pub verified: bool,
    pub builtin: bool,
    pub has_panel: bool,
    pub tags: Vec<String>,
    pub lamp: String,
    pub status: String,
    pub path: String,
}

impl Row {
    /// 检索用的合并文本（名称 / id / 标签 / 描述，均已小写）。
    ///
    /// 名称与描述在解析 `config.json` 时已经按当前语言挑好（见
    /// [`plugin_host::config::pick_localized`]），所以这里直接拼就是当前语言的那一份。
    fn blob(&self) -> String {
        let mut s = format!(
            "{} {} {} {}",
            self.name,
            self.id,
            self.tags.join(" "),
            self.desc
        );
        s.make_ascii_lowercase();
        s
    }

    pub fn to_slint(&self) -> PluginRow {
        let tags: Vec<SharedString> = self.tags.iter().map(|t| t.as_str().into()).collect();
        PluginRow {
            id: self.id.as_str().into(),
            name: self.name.as_str().into(),
            version: self.version.as_str().into(),
            desc: self.desc.as_str().into(),
            loaded: self.loaded,
            enabled: self.enabled,
            kind: self.kind.as_str().into(),
            author: self.author.as_str().into(),
            entry: self.entry.as_str().into(),
            verified: self.verified,
            builtin: self.builtin,
            has_panel: self.has_panel,
            tags: ModelRc::from(Rc::new(VecModel::from(tags))),
            lamp: self.lamp.as_str().into(),
            status: self.status.as_str().into(),
            path: self.path.as_str().into(),
        }
    }
}

/// kv 里的状态字段（插件上次回传的 lamp / status）。
fn kv_str(store: &KvStore, id: &str, key: &str) -> String {
    store
        .get_all(id)
        .get("_state")
        .and_then(|s| s.get(key))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// 扫描全部插件（新格式 + 旧格式插件包 + 单文件 wasm）。
pub async fn scan_rows(ctx: &Arc<Ctx>) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    let enabled_map = ctx
        .cfg
        .lock()
        .map(|c| c.plugin_enabled.clone())
        .unwrap_or_default();
    let builtin = builtin_ids();
    let root = plugins_dir();
    let gv = gui_version();
    let mut seen: Vec<String> = Vec::new();

    // 1) 新格式插件包（目录 + config.json）
    if let Ok(rd) = std::fs::read_dir(&root) {
        for entry in rd.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            // 单文件插件（<id>.wasm）在下面单独处理
            if plugin_host::config::ConfigFileNames::detect(&dir).is_none() {
                continue;
            }
            let is_builtin = |id: &str| builtin.iter().any(|b| b == id);
            match bundle::load_from_dir(&dir, &gv) {
                Ok((cfg, _rep)) => {
                    let id = cfg.id.clone();
                    seen.push(id.clone());
                    let panel = !cfg.plugin_setting.controls.is_empty();
                    rows.push(Row {
                        enabled: enabled_map.get(&id).copied().unwrap_or(false),
                        lamp: kv_str(&ctx.store, &id, "lamp"),
                        status: kv_str(&ctx.store, &id, "status"),
                        loaded: true,
                        verified: true,
                        builtin: is_builtin(&id),
                        has_panel: panel,
                        kind: "package".into(),
                        author: cfg.author.clone(),
                        entry: cfg.entry.clone(),
                        tags: cfg.tags.clone(),
                        desc: cfg.description.clone(),
                        name: cfg.name.clone(),
                        version: cfg.version.clone(),
                        path: dir.display().to_string(),
                        id,
                    });
                }
                Err(e) => {
                    // 校验失败也要列出来，否则用户看不出「为什么插件没生效」
                    let Some(cfg) = bundle::read_config_lenient(&dir) else {
                        continue;
                    };
                    let id = cfg.id.clone();
                    seen.push(id.clone());
                    rows.push(Row {
                        enabled: false,
                        lamp: "err".into(),
                        status: format!("{e:#}"),
                        loaded: false,
                        verified: false,
                        builtin: is_builtin(&id),
                        has_panel: !cfg.plugin_setting.controls.is_empty(),
                        kind: "package".into(),
                        author: cfg.author.clone(),
                        entry: cfg.entry.clone(),
                        tags: cfg.tags.clone(),
                        desc: cfg.description.clone(),
                        name: cfg.name.clone(),
                        version: cfg.version.clone(),
                        path: dir.display().to_string(),
                        id,
                    });
                }
            }
        }
    }

    // 2) 旧格式插件包（plugin.json + manifest.sha256）
    if let Ok(rd) = std::fs::read_dir(&root) {
        for entry in rd.flatten() {
            let dir = entry.path();
            if !dir.is_dir() || !dir.join("plugin.json").is_file() {
                continue;
            }
            let (meta, verified, status) = match plugin_host::package::load_from_dir(&dir, &gv) {
                Ok((m, _)) => (m, true, String::new()),
                Err(e) => match read_plugin_json_lenient(&dir) {
                    Some(m) => (m, false, format!("{e:#}")),
                    None => continue,
                },
            };
            if seen.iter().any(|s| s == &meta.id) {
                continue;
            }
            let enabled = enabled_map.get(&meta.id).copied().unwrap_or(false);
            seen.push(meta.id.clone());
            rows.push(Row {
                enabled: enabled && verified,
                lamp: if verified {
                    String::new()
                } else {
                    "err".into()
                },
                loaded: verified,
                verified,
                has_panel: false,
                builtin: false,
                kind: "package".into(),
                author: meta.author.clone(),
                entry: meta.entry_file.clone(),
                tags: Vec::new(),
                desc: meta.description.clone(),
                name: meta.name.clone(),
                version: meta.version.clone(),
                status,
                path: dir.display().to_string(),
                id: meta.id.clone(),
            });
        }
    }

    // 3) 单文件 WASM 插件（旧机制，保留兼容）
    if let Ok(rd) = std::fs::read_dir(&root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("wasm") || !p.is_file() {
                continue;
            }
            if let Ok(m) = ctx.host.load_manifest(&p).await {
                if seen.iter().any(|s| s == &m.id) {
                    continue;
                }
                seen.push(m.id.clone());
                // 单文件 wasm 没有 config.json，所以**没有声明式面板**：
                // 这里若置 true，通用面板会去读不存在的 config.json 并报错。
                let has_panel = false;
                // 单文件插件不再随程序发布（插件资产一律是目录包），所以没有内置徽标；
                // 是否「随程序发布」完全由 `assets/plugins/` 里有没有同名包决定。
                let ships = false;
                rows.push(Row {
                    enabled: enabled_map.get(&m.id).copied().unwrap_or(true),
                    kind: "wasm".into(),
                    loaded: true,
                    verified: true,
                    builtin: ships,
                    has_panel,
                    tags: Vec::new(),
                    author: String::new(),
                    entry: String::new(),
                    lamp: String::new(),
                    status: String::new(),
                    desc: m.description.clone(),
                    name: m.name.clone(),
                    version: m.version.clone(),
                    path: p.display().to_string(),
                    id: m.id.clone(),
                });
            }
        }
    }

    rows.sort_by(|a, b| (!a.builtin, &a.name).cmp(&(!b.builtin, &b.name)));
    rows
}

fn read_plugin_json_lenient(dir: &Path) -> Option<plugin_host::package::PluginJson> {
    let text = std::fs::read_to_string(dir.join("plugin.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// 按检索词过滤（空词 = 全部）。
pub fn filter_rows(rows: &[Row], needle: &str) -> Vec<Row> {
    let n = needle.trim().to_ascii_lowercase();
    if n.is_empty() {
        return rows.to_vec();
    }
    rows.iter()
        .filter(|r| r.blob().contains(&n))
        .cloned()
        .collect()
}

// ---------------- 调用插件 ----------------

/// 打开插件目录（explorer → cmd start 回退），是 `fs.open_dir` 与「打开目录」按钮的共用实现。
pub fn open_path(p: &str) -> Result<()> {
    let mut ok = std::process::Command::new("explorer.exe")
        .arg(p)
        .spawn()
        .is_ok();
    if !ok {
        ok = std::process::Command::new("cmd.exe")
            .args(["/c", "start", "", p])
            .spawn()
            .is_ok();
    }
    if ok {
        Ok(())
    } else {
        bail!("{}", rcgui_i18n::f("无法打开 {}", &[&(p)]))
    }
}

/// 表单取值（kv 里的 `form` 对象，键为控件 key，值统一按字符串存）。
pub fn form_of(store: &KvStore, id: &str) -> Map<String, Value> {
    store
        .get_all(id)
        .get("form")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default()
}

/// 任意 JSON 值按字符串取（表单里的值统一按字符串用）。
fn value_as_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 传给插件的**有效表单**：声明式 `default` 打底，kv 里真正存过的非空值覆盖。
///
/// 为什么不能只传 [`form_of`]：面板渲染在字段为空时用控件 `default` 兜底
/// （见 `compose` 的 `Field` 分支），所以界面上「用户名 gui」看起来是填好的；
/// 但插件拿到的一直是 kv 里存过的键，声明式默认值从没进过 form。插件按空值行动，
/// 就会启动一个**没有任何鉴权**的 rclone —— rc 只放行 `NoAuth` 接口
/// （`core/version` / `rc/list`），挂载、服务、参数读取全部 403。
/// 实测：一键 rclone 的 `rc_user` 默认值 `"gui"` 就是这样丢的，5 项自动恢复全失败。
///
/// 规则与渲染兜底**保持一致**：空串视同未填（回落 `default`），
/// 这样 UI 显示什么、插件就收到什么。默认值只在内存里合并，**不写回磁盘**
/// —— 写回会把「用户没填过」变成「用户填过」，以后改插件默认值就再也生效不了。
pub fn effective_form(setting: &PluginSetting, store: &KvStore, id: &str) -> Map<String, Value> {
    let stored = form_of(store, id);
    let mut form = Map::new();
    for c in &setting.controls {
        if c.default.is_empty() {
            continue;
        }
        let filled = stored
            .get(&c.key)
            .map(value_as_str)
            .filter(|s| !s.is_empty());
        let v = filled.unwrap_or_else(|| c.default.clone());
        if !v.is_empty() {
            form.insert(c.key.clone(), Value::String(v));
        }
    }
    // 控件没声明默认值、但 form 里已经存在的键（用户填过的、插件 `values` 回写的）
    // 一律原样带上，不能被合并过程吃掉。
    for (k, v) in stored {
        form.entry(k).or_insert(v);
    }
    form
}

/// 表单被改过多少次。刷新面板前先取一次、回来再比一次：
/// 期间用户又敲了字，这份响应就是过期的，丢掉，免得旧结果盖掉新输入。
static FORM_REV: AtomicU64 = AtomicU64::new(0);

/// 当前表单版本号。只增不减，调用方用 `!=` 判断"期间有没有人动过表单"。
pub fn form_rev() -> u64 {
    FORM_REV.load(Ordering::SeqCst)
}

/// 写一个表单字段（用户输入时立刻落盘，避免崩溃丢配置）。
pub fn set_form_field(store: &KvStore, id: &str, key: &str, value: &str) {
    // 英文界面里下拉框显示的是译文，落盘前必须还原成插件认识的原值。
    let value = display_to_value(id, key, value);
    let mut form = form_of(store, id);
    form.insert(key.to_string(), Value::String(value));
    let _ = store.set(id, "form", Value::Object(form));
    // 每个字符都算一次改动：在途的旧刷新据此判定自己过期
    FORM_REV.fetch_add(1, Ordering::SeqCst);
}

/// 下拉框回传的是**显示文案**，落盘前按 `config.json` 的选项表反查回落盘值。
///
/// 运行时候选（`choices.<key>`）的显示文案与值相同，原样返回即可；自由输入的
/// 路径 / 端口也走这条兜底，所以查不到时不做任何加工。
fn display_to_value(id: &str, key: &str, shown: &str) -> String {
    let Some((_, cfg)) = loaded_config(id) else {
        return shown.to_string();
    };
    for c in &cfg.plugin_setting.controls {
        if c.key == key {
            for o in &c.options {
                if o.label() == shown {
                    return o.value().to_string();
                }
            }
        }
    }
    shown.to_string()
}

/// 把插件目录 + config 找出来（只处理新格式）。
pub fn loaded_config(id: &str) -> Option<(PathBuf, PluginConfig)> {
    let dir = plugins_dir().join(plugin_host::config::sanitize_dir_name(id));
    let cfg = bundle::read_config_lenient(&dir)?;
    Some((dir, cfg))
}

/// 当前时间，按插件的需要拆成几个常用形状。
///
/// 插件是无状态的 WASI 程序，拿不到宿主时钟（只能 `clock_time_get`，还要自己算时区），
/// 因此宿主每轮都把它填进 `params.now`：
/// - `unix`：秒
/// - `unix_ms`：毫秒
/// - `local`：`YYYY-MM-DDTHH:MM:SS`（本地时区）
/// - `date`：`YYYY-MM-DD`
/// - `tz_offset_min`：本地时区相对 UTC 的分钟数
pub fn now_json() -> Value {
    use chrono::Local;
    let now = Local::now();
    json!({
        "unix": now.timestamp(),
        "unix_ms": now.timestamp_millis(),
        "local": now.format("%Y-%m-%dT%H:%M:%S").to_string(),
        "date": now.format("%Y-%m-%d").to_string(),
        "time": now.format("%H:%M:%S").to_string(),
        "tz_offset_min": now.offset().local_minus_utc() / 60,
    })
}

/// 把一次 HTTP 请求转给插件的 HTTP 入口（`config.json` 里的 `http_entry: true`）。
///
/// 宿主不认识任何具体路由：`path` 原样交给插件，插件自己决定 200/404 与响应格式。
/// 参数形状（插件视角）：
/// ```json
/// {"http":{"method":"POST","path":"/upload","query":"a=1","headers":{...},
///          "body_b64":"...","remote_addr":"127.0.0.1:1234"}}
/// ```
/// `body_b64` 用 base64 而不是字符串：上传的可能是任意二进制（图片），
/// JSON 字符串装不下非 UTF-8 字节。
pub async fn dispatch_http(ctx: &Arc<Ctx>, id: &str, req: Value) -> Result<Value> {
    let (dir, cfg) =
        loaded_config(id).ok_or_else(|| anyhow!("{}", rcgui_i18n::f("找不到插件 {}", &[&(id)])))?;
    if !cfg.http_entry {
        bail!("{}", rcgui_i18n::f("插件 {} 没有声明 HTTP 入口", &[&(id)]));
    }
    let mut params = json!({
        "action": "http",
        "http": req,
        "form": Value::Object(effective_form(&cfg.plugin_setting, &ctx.store, id)),
        "now": now_json(),
    });
    if let Some(obj) = params.as_object_mut() {
        obj.insert("live".into(), ctx.caps().live());
    }
    call_entry(ctx, id, &dir, &cfg, params).await
}

/// 调一次插件：`action` 由 config.json 的 action 控件决定。
pub(crate) async fn call_plugin(
    ctx: &Arc<Ctx>,
    id: &str,
    action: &str,
    extra: Value,
) -> Result<Value> {
    let (dir, cfg) =
        loaded_config(id).ok_or_else(|| anyhow!("{}", rcgui_i18n::f("找不到插件 {}", &[&(id)])))?;
    let mut params = json!({
        "action": action,
        // 必须是合并过声明式默认值的有效表单：插件看到的要和界面显示的一致，
        // 否则「界面上填好了、插件收到空值」（见 effective_form 的说明）。
        "form": Value::Object(effective_form(&cfg.plugin_setting, &ctx.store, id)),
        "now": now_json(),
    });
    if let Some(obj) = params.as_object_mut() {
        if let Some(extra) = extra.as_object() {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    let out = call_entry(ctx, id, &dir, &cfg, params)
        .await
        .map_err(|e| anyhow!("{e:#}"))?;
    // result.body 是插件的业务返回；没有 body 时按空对象处理
    Ok(out.get("body").cloned().unwrap_or(Value::Null))
}

/// 真正执行一次插件调用，返回完整的 `result`（含 `status`/`headers`/`body` 等）。
///
/// 面板与 HTTP 入口共用这一层：差别只在 `params` 的形状。
async fn call_entry(
    ctx: &Arc<Ctx>,
    id: &str,
    dir: &Path,
    cfg: &PluginConfig,
    params: Value,
) -> Result<Value> {
    if !cfg.entry_is_wasm() {
        bail!(
            "{}",
            rcgui_i18n::f("插件 {} 的入口不是 WASM，无法执行", &[&(id)])
        );
    }
    let entry = dir.join(&cfg.entry);
    if !entry.is_file() {
        bail!(
            "{}",
            rcgui_i18n::f("入口文件不存在: {}", &[&(entry.display())])
        );
    }
    let allowed = Allowed::from_groups(&cfg.capabilities);
    ctx.host
        .invoke_with(&entry, "request", params, Some(ctx.caps()), id, &allowed)
        .await
}

/// 处理插件返回的 `body`：写回表单/状态，返回需要提示的消息。
/// 面板按钮的纯数据形式（`PanelBtn` 含 `SharedString`，不可跨线程）。
#[derive(Clone, Default)]
pub struct BtnData {
    pub label: String,
    pub action: String,
    pub style: String,
    pub enabled: bool,
}

/// 面板行的纯数据形式。
///
/// `PanelRow`（Slint 生成的结构体）里带 `ModelRc`，内部是 `Rc`，
/// 既不是 `Send` 也不能跨线程移动；而面板是在 tokio 工作线程上合成、
/// 再通过 `upgrade_in_event_loop` 送回 UI 线程的。因此这里用一份纯数据
/// 中转，UI 线程闭包内部再调用 [`panel_to_slint`] 转成 Slint 结构体。
#[derive(Clone, Default)]
pub struct PanelData {
    pub kind: String,
    pub key: String,
    pub label: String,
    pub text: String,
    pub value: String,
    pub field_kind: String,
    pub placeholder: String,
    pub options: Vec<String>,
    pub selected_index: i32,
    pub buttons: Vec<BtnData>,
    pub progress: i32,
    pub ok: bool,
    pub lamp: String,
    pub warning: bool,
    pub enabled: bool,
    /// 这一行属于哪一页，存**本地化后的显示标签**（不是 `pages[].id`）。
    ///
    /// 界面拿它和 `panel-pages` 里的文字逐字比较来筛行，所以两边必须是同一份
    /// 字符串；空串表示每页都显示。插件没声明 `pages` 时宿主按 group 自动分组，
    /// 连 group 都没有就全是空串，界面退化成原来的单页。
    pub page: String,
    /// `kind == "image"` 时这一行要显示的位图：RGBA 字节 + 宽 + 高。
    ///
    /// 解码放在合成线程（磁盘 IO 与解码都不该占 UI 线程），`slint::Image`
    /// 等到 UI 线程才由 [`PanelData::to_slint`] 构造。
    pub image: Option<(Vec<u8>, u32, u32)>,
}

impl PanelData {
    fn to_slint(&self) -> PanelRow {
        let options: Vec<SharedString> = self.options.iter().map(|o| o.as_str().into()).collect();
        let buttons: Vec<PanelBtn> = self
            .buttons
            .iter()
            .map(|b| PanelBtn {
                label: b.label.as_str().into(),
                action: b.action.as_str().into(),
                style: b.style.as_str().into(),
                enabled: b.enabled,
            })
            .collect();
        PanelRow {
            kind: self.kind.as_str().into(),
            key: self.key.as_str().into(),
            label: self.label.as_str().into(),
            text: self.text.as_str().into(),
            value: self.value.as_str().into(),
            field_kind: self.field_kind.as_str().into(),
            placeholder: self.placeholder.as_str().into(),
            options: ModelRc::from(Rc::new(VecModel::from(options))),
            selected_index: self.selected_index,
            buttons: ModelRc::from(Rc::new(VecModel::from(buttons))),
            progress: self.progress,
            ok: self.ok,
            lamp: self.lamp.as_str().into(),
            warning: self.warning,
            enabled: self.enabled,
            page: self.page.as_str().into(),
            img: match &self.image {
                Some((bytes, w, h)) => slint::Image::from_rgba8(slint::SharedPixelBuffer::<
                    slint::Rgba8Pixel,
                >::clone_from_slice(
                    bytes, *w, *h
                )),
                None => slint::Image::default(),
            },
        }
    }
}

/// 把纯数据面板转成 Slint 模型（**必须在 UI 线程调用**）。
pub fn panel_to_slint(rows: &[PanelData]) -> Vec<PanelRow> {
    rows.iter().map(|r| r.to_slint()).collect()
}

/// 名字里带这些词的键，值一律不进调试输出。
///
/// 按 `.`/`-`/`_`/`:` 切成段逐段比较，所以 `site.token`、`api_key`、`rclone-password`
/// 都能命中。`key` 也收进来了：多遮一个普通键只是少看点信息，漏一个凭据就收不回来。
const SECRET_KEY_PARTS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "pass",
    "secret",
    "token",
    "auth",
    "authorization",
    "bearer",
    "credential",
    "credentials",
    "apikey",
    "key",
    "session",
    "cookie",
    "signature",
];

fn key_is_secret(key: &str) -> bool {
    key.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .any(|part| SECRET_KEY_PARTS.contains(&part.to_ascii_lowercase().as_str()))
}

/// 遮掉一个值，但保留"空 / 非空、多长"这两条排查时要看的信息。
fn mask_value(v: &str) -> String {
    if v.is_empty() {
        String::new()
    } else {
        format!("••••（{} 字符）", v.chars().count())
    }
}

/// `RCGUI_PANEL_DUMP=<插件 id>` 的输出正文。
///
/// 密码框（`field_kind == "password"`）和名字像凭据的键，值只留圆点；其余值跑一遍
/// [`crate::logging::redact`]，遮掉 URL 里的 userinfo/查询串和 `token=` 这类片段。
/// 行数、键名、按钮、状态照常打印——调试面板外观不需要真实凭据，而这些输出经常被
/// 整段贴进聊天窗口或 issue。
pub fn dump_rows_text(rows: &[PanelData]) -> String {
    let mut out = String::new();
    for r in rows {
        let secret = r.field_kind.eq_ignore_ascii_case("password") || key_is_secret(&r.key);
        let buttons: Vec<String> = r
            .buttons
            .iter()
            .map(|b| format!("{}/{}", b.label, b.action))
            .collect();
        let value = if secret {
            mask_value(&r.value)
        } else {
            crate::logging::redact(&r.value)
        };
        out.push_str(&format!(
            "[{}] key={} label={:?} value={:?}\n",
            r.kind, r.key, r.label, value
        ));
        out.push_str(&format!("    text={:?}\n", crate::logging::redact(&r.text)));
        out.push_str(&format!(
            "    field={} options={:?} sel={}\n",
            r.field_kind, r.options, r.selected_index
        ));
        out.push_str(&format!(
            "    buttons={:?} enabled={} lamp={} ok={} warn={}\n",
            buttons, r.enabled, r.lamp, r.ok, r.warning
        ));
        if let Some((_, w, h)) = &r.image {
            out.push_str(&format!("    image={w}x{h}\n"));
        }
    }
    out.push_str(&format!("-- total {} rows\n", rows.len()));
    out
}

/// 把扫描结果转成 Slint 模型（**必须在 UI 线程调用**，`PluginRow` 含 `ModelRc`）。
pub fn rows_to_slint(rows: &[Row]) -> Vec<PluginRow> {
    rows.iter().map(|r| r.to_slint()).collect()
}

/// 面板里出现过的页标签，按首次出现顺序去重。
///
/// 空串不算一页：它是「哪一页都显示」的行（插件没声明分页时的全部行、以及
/// 分页声明里第一页之前的公共内容），把它当页名会多出一个空白的页签。
pub fn pages_of(rows: &[PanelData]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in rows {
        if r.page.is_empty() {
            continue;
        }
        if !out.iter().any(|p| p == &r.page) {
            out.push(r.page.clone());
        }
    }
    out
}

/// 重开面板之后该停在哪一页。
///
/// `old_plugin` / `old_page` 是**清空面板之前**读到的状态，`new_plugin` 是这次要
/// 打开的那个，`pages` 是重建出来的页列表。
///
/// 只有同一个插件才回到原来那页：刷新面板、退出轻量模式都走这条路，用户没换插件，
/// 就不该被弹回第一页。换成另一个插件时必须重置——两个插件可能有同名的页，
/// 沿用旧页名会让人停在自己没点过的那一页上。旧页在新面板里已经不存在（插件改了
/// `pages` 声明）也退回第一页，否则带页名的行全被筛掉，只剩一片空白。
pub fn page_after_reopen(
    old_plugin: &str,
    old_page: &str,
    new_plugin: &str,
    pages: &[String],
) -> String {
    let same_plugin = !old_plugin.is_empty() && old_plugin == new_plugin;
    if same_plugin && pages.iter().any(|p| p == old_page) {
        return old_page.to_string();
    }
    pages.first().cloned().unwrap_or_default()
}

/// 重开面板之前先记下的状态：哪个插件、停在哪一页。
///
/// 存在的理由只有一个顺序问题：`Cmd::PluginPanelOpen` 会先清空面板，清空会把
/// `panel-page` 抹成空串；等行建好再去读，读到的永远是空的。所以必须**先
/// `capture`，再清空**，最后拿这份记录 `resolve` 出该停的页。
/// `capture` 与 `resolve` 分处两个 UI 回调，中间隔着一次清空，所以要能复制出来带走。
#[derive(Clone)]
pub struct PanelReopen {
    old_plugin: String,
    old_page: String,
}

impl PanelReopen {
    /// 记下"清空之前"的状态。传进清空之后的值没有意义，只会退回第一页。
    pub fn capture(plugin: &str, page: &str) -> Self {
        PanelReopen {
            old_plugin: plugin.to_string(),
            old_page: page.to_string(),
        }
    }

    /// 重建行之后，算出该显示哪一页。
    pub fn resolve(&self, new_plugin: &str, rows: &[PanelData]) -> String {
        page_after_reopen(
            &self.old_plugin,
            &self.old_page,
            new_plugin,
            &pages_of(rows),
        )
    }
}

thread_local! {
    /// 面板行的模型只留一个实例。ListView 记的是"模型里第 i 行"，换一个新模型等于把
    /// 所有行重造一遍：正在输入的框会失焦、光标跳回开头、没上屏的输入法候选被吃掉。
    /// 所以重拉面板时只换内容（`set_vec`），打字途中的刷新更只贴变了的那几行
    /// （见 [`patch_panel`]）。
    static PANEL_ROWS: Rc<VecModel<PanelRow>> = Rc::new(VecModel::from(Vec::<PanelRow>::new()));
}

/// 面板行模型（UI 线程里共享的那一个）。
fn panel_model() -> Rc<VecModel<PanelRow>> {
    PANEL_ROWS.with(|m| m.clone())
}

/// 把面板行、页签和指定的页推到界面（**必须在 UI 线程调用**）。
///
/// 页由调用方决定：`page_after_reopen` 算好再传进来，这里不再自己猜。
pub fn apply_panel_with_page(ui: &crate::MainWindow, rows: &[PanelData], page: &str) {
    let g = ui.global::<crate::PluginsG>();
    let list = panel_to_slint(rows);
    let rows_model = panel_model();
    rows_model.set_vec(list);
    g.set_panel_rows(ModelRc::from(rows_model));

    let pages = pages_of(rows);
    let model: Vec<SharedString> = pages.iter().map(|p| p.as_str().into()).collect();
    g.set_panel_pages(ModelRc::from(Rc::new(VecModel::from(model))));
    g.set_panel_page(page.into());
}

/// 重建当前插件的面板（**必须在 UI 线程调用**）。
///
/// 用于"还是这个插件、只是想重新取一遍行"的场合：插件 id 没变，所以当前页
/// 能留就留，留不住才退回第一页。
pub fn apply_panel(ui: &crate::MainWindow, rows: &[PanelData]) {
    let g = ui.global::<crate::PluginsG>();
    let id = g.get_panel_plugin().to_string();
    let cur = g.get_panel_page().to_string();
    let page = page_after_reopen(&id, &cur, &id, &pages_of(rows));
    apply_panel_with_page(ui, rows, &page);
}

/// 按 `PanelReopen` 的记录重开面板（**必须在 UI 线程调用**）。
///
/// 与 `apply_panel` 的区别只在这份"清空之前"的状态：`PluginPanelOpen` 会先
/// 清空面板，等行建好时已经无从知道用户原来停在哪一页了。
pub fn apply_panel_reopened(
    ui: &crate::MainWindow,
    rows: &[PanelData],
    new_plugin: &str,
    before: &PanelReopen,
) {
    let page = before.resolve(new_plugin, rows);
    apply_panel_with_page(ui, rows, &page);
}

/// 清空面板：行、页签、当前页一起清。
///
/// 只清行会留下上一个插件的页签，用户点进去什么也没有。
pub fn clear_panel(ui: &crate::MainWindow) {
    let g = ui.global::<crate::PluginsG>();
    let rows_model = panel_model();
    rows_model.set_vec(Vec::<PanelRow>::new());
    g.set_panel_rows(ModelRc::from(rows_model));
    let none: Vec<SharedString> = Vec::new();
    g.set_panel_pages(ModelRc::from(Rc::new(VecModel::from(none))));
    g.set_panel_page("".into());
}

/// 把插件回的 `values` 合并回表单。
///
/// 只在"用户没在打字"的时机用：插件会顺手规范化这些值（例如去掉末尾 `/`），
/// 合并回去会改写用户刚敲的字、并把光标顶到别处。
fn merge_values(ctx: &Arc<Ctx>, id: &str, body: &Value) {
    // 1) values → 表单
    if let Some(values) = body.get("values").and_then(|v| v.as_object()) {
        let mut form = form_of(&ctx.store, id);
        for (k, v) in values {
            let s = value_as_str(v);
            form.insert(k.clone(), Value::String(s));
        }
        let _ = ctx.store.set(id, "form", Value::Object(form));
    }
}

/// 记下插件回的状态、校验项和下拉候选；不碰表单。
fn apply_state(ctx: &Arc<Ctx>, id: &str, body: &Value) {
    // 2) 状态
    let mut state = Map::new();
    if let Some(s) = body.get("status").and_then(|v| v.as_str()) {
        state.insert("status".into(), Value::String(s.to_string()));
    }
    if let Some(s) = body.get("lamp").and_then(|v| v.as_str()) {
        state.insert("lamp".into(), Value::String(s.to_string()));
    }
    if let Some(c) = body.get("checks") {
        state.insert("checks".into(), c.clone());
    }
    if !state.is_empty() {
        let mut old = ctx
            .store
            .get_all(id)
            .get("_state")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        for (k, v) in state {
            old.insert(k, v);
        }
        let _ = ctx.store.set(id, "_state", Value::Object(old));
    }
    // 2b) choices（下拉候选）也记下来：动作返回的候选要在面板重拉后继续显示，
    //     否则「刷新远程」这类按钮点完就白点了。
    if let Some(choices) = body.get("choices").and_then(|v| v.as_object()) {
        let mut old = ctx
            .store
            .get_all(id)
            .get("_state")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let mut merged = old
            .get("choices")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        for (k, v) in choices {
            // 空数组是「这个字段没有候选了」，不能留着旧候选
            match v.as_array() {
                Some(a) if a.is_empty() => {
                    merged.remove(k);
                }
                _ => {
                    merged.insert(k.clone(), v.clone());
                }
            }
        }
        old.insert("choices".into(), Value::Object(merged));
        let _ = ctx.store.set(id, "_state", Value::Object(old));
    }
}

/// 插件要弹的提示，转成 `toast` 用的 (级别, 文案)。
fn toast_of(body: &Value) -> Option<(i32, String)> {
    // 3) 提示
    body.get("toast").and_then(|t| {
        let msg = t.get("message").and_then(|m| m.as_str())?.to_string();
        let kind = match t.get("level").and_then(|l| l.as_str()) {
            Some("err") => 2,
            Some("warn") => 1,
            _ => 0,
        };
        Some((kind, msg))
    })
}

fn apply_body(ctx: &Arc<Ctx>, id: &str, body: &Value) -> Option<(i32, String)> {
    merge_values(ctx, id, body);
    apply_state(ctx, id, body);
    toast_of(body)
}

/// 把 `rc` 声明应用到连接设置（插件决定该连哪里，宿主只负责执行）。
async fn apply_rc(
    ctx: &Arc<Ctx>,
    ui: &slint::Weak<crate::MainWindow>,
    body: &Value,
    hold: bool,
) -> Result<()> {
    let Some(rc) = body.get("rc") else {
        return Ok(());
    };
    let url = rc.get("url").and_then(|v| v.as_str()).unwrap_or("");
    if url.is_empty() {
        return Ok(());
    }
    let user = rc.get("user").and_then(|v| v.as_str()).unwrap_or("");
    let pass = rc.get("pass").and_then(|v| v.as_str()).unwrap_or("");
    {
        let mut cfg = ctx.cfg.lock().unwrap();
        cfg.rclone.url = url.to_string();
        cfg.rclone.user = user.to_string();
        cfg.rclone.pass = pass.to_string();
        let _ = config::save(&cfg);
    }
    if rc.get("connect").and_then(|v| v.as_bool()).unwrap_or(false) {
        // 插件把 rclone 拉起来之后由它给出 rc 端点，宿主负责连上——并且**必须**顺手
        // 恢复档案里记住的挂载/服务：冷启动时 rclone 还没起来，启动流程里的
        // `if ready` 分支被跳过（那时 `ready == false`，走的是「让插件去启动」），
        // 于是 replay 再也没人调用，用户看到的是「一键 rclone 启动成功，但挂载/服务
        // 列表是空的」（会话 16 宿主实测）。
        let mut out = crate::connect_report_with(ctx, true).await;
        // `hold`：用户点了「启动 rclone」时，面板 loading 必须撑到握手成功为止。
        // 插件 spawn 完进程就回传 rc 端点，而 rclone 往往还没 bind 上端口，宿主只探
        // 一次的话 loading 会在「已启动，正在连接…」就收掉（会话 27 宿主实测：
        // 2.5 s 收掉、握手其实还在路上）。这里补几次短探测覆盖这段竞态，硬上限 1.6 s；
        // 真慢的机器仍由下面的 spawn_connect_retry 接手（最多 40 s）。
        let mut tries = 0;
        if hold {
            while !out.view.live && tries < 4 {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                out = crate::connect_report_with(ctx, true).await;
            }
        }
        let live = out.view.live;
        crate::apply_conn_view(ui, out.view);
        if live {
            crate::spawn_restore(ctx, ui);
        } else {
            // 插件刚 spawn 出来的 rclone 可能还没 bind 上端口（TCG 客机实测能慢
            // 20 秒）：交给后台按间隔重试，连上后自动补挂载/服务恢复。
            crate::spawn_connect_retry_with(ctx, ui, true);
        }
    }
    Ok(())
}

// ---------------- 面板合成 ----------------

fn control_enabled(body: &Value, key: &str, default: bool) -> bool {
    body.get("enabled")
        .and_then(|e| e.get(key))
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

fn hint_text(body: &Value, key: &str, fallback: &str) -> String {
    body.get("hints")
        .and_then(|h| h.get(key))
        .and_then(|v| v.as_str())
        .unwrap_or(fallback)
        .to_string()
}

/// 把上次动作留下的下拉候选合回去：面板重拉时插件回的是 `state`，里面通常
/// 不带 `choices`，不补就会让「刷新远程 / 浏览路径」的结果一闪而过。
fn merge_saved_choices(store: &KvStore, id: &str, mut body: Value) -> Value {
    let saved = store
        .get_all(id)
        .get("_state")
        .and_then(|v| v.get("choices"))
        .cloned()
        .unwrap_or(Value::Null);
    if saved.is_null() {
        return body;
    }
    if !body.is_object() {
        body = json!({});
    }
    let mut merged = saved.as_object().cloned().unwrap_or_default();
    if let Some(own) = body.get("choices").and_then(|v| v.as_object()) {
        for (k, v) in own {
            merged.insert(k.clone(), v.clone());
        }
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("choices".into(), Value::Object(merged));
    }
    body
}

/// 某个字段的下拉候选（插件通过 `body.choices.<key>` 提供）。
///
/// `path` 与 `select` 两类字段都用它：`path` 只认这里的候选（历史路径 / 子目录），
/// `select` 这里有值就覆盖 `config.json` 里写死的 `options`（如 rclone 远端列表），
/// 没有则退回静态 `options`。返回空列表表示「这次没候选」，前端据此决定显不显示 ▾。
fn choices_for(body: &Value, key: &str) -> Vec<String> {
    body.get("choices")
        .and_then(|c| c.get(key))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// 合成面板行：声明式控件 + 插件运行时状态 → 一维列表。
fn compose(
    setting: &PluginSetting,
    body: &Value,
    form: &Map<String, Value>,
    _id: &str,
) -> Vec<PanelData> {
    let mut out: Vec<PanelData> = Vec::new();
    let mut pending: Vec<BtnData> = Vec::new();
    let mut pending_line = String::new();
    let mut pending_page = String::new();

    fn flush(out: &mut Vec<PanelData>, pending: &mut Vec<BtnData>, line: &mut String, page: &str) {
        if pending.is_empty() {
            return;
        }
        out.push(PanelData {
            kind: "actions".into(),
            key: line.clone(),
            page: page.to_string(),
            buttons: std::mem::take(pending),
            enabled: true,
            ..Default::default()
        });
        line.clear();
    }

    // 每个控件归哪一页。标签直接用插件给的本地化文案（`pages[].label` 已在解析
    // config 时按当前语言挑好），界面拿它跟 `PanelRow.page` 逐字比较来筛行，
    // 所以两边必须是同一份字符串。
    //
    // 旧插件没有 `pages` 声明：把 group 的标题当页名 —— 它们本来就用 group 把面板
    // 分成几段，这样不用改插件也能得到页签。第一个 group 之前的内容没有归属，
    // 留空串（空串的意图是「哪一页都显示」）。group 行本身也留在它自己那一页里，
    // 看起来和页签名重复，但它的正文可能带着插件的动态提示，删掉就丢了信息。
    let pages_of_control: Vec<String> = if setting.pages.is_empty() {
        let mut cur = String::new();
        setting
            .controls
            .iter()
            .map(|c| {
                if c.kind_enum().ok() == Some(ControlKind::Group) && !c.label.trim().is_empty() {
                    cur = c.label.trim().to_string();
                }
                cur.clone()
            })
            .collect()
    } else {
        let by_id: std::collections::HashMap<&str, &str> = setting
            .pages
            .iter()
            .map(|p| (p.id.as_str(), p.label.as_str()))
            .collect();
        setting
            .controls
            .iter()
            .map(|c| {
                by_id
                    .get(c.page.as_str())
                    .copied()
                    .unwrap_or("")
                    .to_string()
            })
            .collect()
    };

    // 插件可以让整段控件消失（`body.hide: ["key", …]`）：光靠 `enabled:false`
    // 只能置灰，登录之后还挂着一整套登录框，看着像没用完的表单。
    let hidden: std::collections::HashSet<&str> = body
        .get("hide")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();

    for (ci, c) in setting.controls.iter().enumerate() {
        let page = pages_of_control.get(ci).cloned().unwrap_or_default();
        if !c.key.trim().is_empty() && hidden.contains(c.key.trim()) {
            continue;
        }
        // 换页时先把上一页攒着的按钮在原页里落一行。跨页合并会让用户在
        // 「基础」页看到一个本来属于「高级」页的按钮，点下去自己也说不清做了什么。
        if !pending.is_empty() && pending_page != page {
            flush(&mut out, &mut pending, &mut pending_line, &pending_page);
        }
        pending_page = page.clone();
        let row_start = out.len();
        let kind = c.kind_enum().unwrap_or(ControlKind::Group);
        match kind {
            ControlKind::Group => {
                flush(&mut out, &mut pending, &mut pending_line, &page);
                let text = hint_text(body, &c.key, &c.label);
                let mut row = simple_row("group", &c.key, "");
                row.label = c.label.clone();
                row.text = text;
                out.push(row);
            }
            ControlKind::Divider => {
                flush(&mut out, &mut pending, &mut pending_line, &page);
                out.push(simple_row("divider", &c.key, ""));
            }
            ControlKind::Status => {
                flush(&mut out, &mut pending, &mut pending_line, &page);
                let lamp = body
                    .get("lamp")
                    .and_then(|v| v.as_str())
                    .unwrap_or(if c.lamp { "warn" } else { "" })
                    .to_string();
                let text = body
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&c.text)
                    .to_string();
                out.push(PanelData {
                    lamp,
                    text,
                    label: c.label.clone(),
                    ..simple_row("status", &c.key, "")
                });
            }
            ControlKind::Hint => {
                flush(&mut out, &mut pending, &mut pending_line, &page);
                let text = hint_text(body, &c.key, &c.text);
                out.push(PanelData {
                    warning: text.starts_with('⚠'),
                    text,
                    ..simple_row("hint", &c.key, "")
                });
            }
            ControlKind::Progress => {
                flush(&mut out, &mut pending, &mut pending_line, &page);
                // 只有插件真的在报进度时才显示这一行。
                // 长任务（下载 / 解压 / 安装）的进度由宿主 caps::ProgressHub 广播到页面
                // 顶部，插件一次调用只跑一轮、拿不到自己内部的中间态，所以这里不做兜底 ——
                // 否则空闲时会留下一条永远 0% 的空进度条。
                if let Some(p) = body.get("progress").and_then(|v| v.as_i64()) {
                    out.push(PanelData {
                        progress: p as i32,
                        label: c.label.clone(),
                        ..simple_row("progress", &c.key, "")
                    });
                }
            }
            // 图片行：插件只给绝对路径（`body.images.<key>`），读盘与解码在这里做。
            ControlKind::Image => {
                flush(&mut out, &mut pending, &mut pending_line, &page);
                let path = body
                    .get("images")
                    .and_then(|v| v.get(c.key.as_str()))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match load_panel_image(path) {
                    Some(image) => out.push(PanelData {
                        image: Some(image),
                        label: c.label.clone(),
                        ..simple_row("image", &c.key, "")
                    }),
                    None => {
                        let hint = hint_text(body, &c.key, &c.text);
                        let text = if path.is_empty() {
                            hint
                        } else if hint.is_empty() {
                            rcgui_i18n::f("图片读不出来：{}", &[&path])
                        } else {
                            format!("{hint}（{path}）")
                        };
                        if !text.is_empty() {
                            out.push(PanelData {
                                warning: true,
                                text,
                                ..simple_row("hint", &c.key, "")
                            });
                        }
                    }
                }
            }
            ControlKind::Checks => {
                flush(&mut out, &mut pending, &mut pending_line, &page);
                let checks = body
                    .get("checks")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if checks.is_empty() {
                    let text = if c.text.is_empty() {
                        rcgui_i18n::t("尚未校验").to_string()
                    } else {
                        c.text.clone()
                    };
                    out.push(PanelData {
                        warning: true,
                        text,
                        ..simple_row("hint", &c.key, "")
                    });
                } else {
                    for ch in checks {
                        out.push(PanelData {
                            ok: ch.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
                            label: ch
                                .get("label")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            value: ch
                                .get("value")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            ..simple_row("check", &c.key, "")
                        });
                    }
                }
            }
            ControlKind::Field => {
                flush(&mut out, &mut pending, &mut pending_line, &page);
                let value = form
                    .get(&c.key)
                    .map(value_as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| c.default.clone());
                // 候选的来源：
                // - path 字段：只认插件运行时给的 `choices.<key>`（历史路径 / 子目录），
                //   静态 `options` 对 path 没有意义，混用会让下拉出现写死的垃圾项；
                // - select 字段：插件给了 `choices.<key>` 就用它（如 rclone 远端列表），
                //   否则退回 config.json 里写死的 `options`。
                let field_kind = FieldKind::as_str(c.field_enum().unwrap_or(FieldKind::Text));
                let runtime_choices = choices_for(body, &c.key);
                // 候选一律先摊成 `(落盘值, 显示文案)`：界面只认文案，
                // 落盘靠 `display_to_value` 反查回值，插件永远收不到译文。
                let mut options: Vec<(String, String)> = if field_kind == "path" {
                    // path 字段只认插件运行时给的候选（子目录 / 历史路径），
                    // 写死的 options 对路径没有意义
                    Vec::new()
                } else if runtime_choices.is_empty() {
                    c.options
                        .iter()
                        .map(|o| (o.value().to_string(), o.label()))
                        .collect()
                } else {
                    runtime_choices
                        .iter()
                        .map(|o| (o.clone(), o.clone()))
                        .collect()
                };
                // 当前值不在候选里就补到第一位：插件还没给候选时（如远程列表要
                // 点「刷新远程」才来），下拉框也必须显示真实值而不是空着。
                if !value.is_empty() && !options.iter().any(|(v, _)| v == &value) {
                    options.insert(0, (value.clone(), value.clone()));
                }
                let sel = options
                    .iter()
                    .position(|(v, _)| v == &value)
                    .map(|i| i as i32)
                    .unwrap_or(0);
                let options: Vec<String> = options.into_iter().map(|(_, label)| label).collect();
                out.push(PanelData {
                    kind: "field".into(),
                    key: c.key.clone(),
                    label: c.label.clone(),
                    value,
                    field_kind: field_kind.into(),
                    placeholder: c.placeholder.clone(),
                    options,
                    selected_index: sel,
                    enabled: control_enabled(body, &c.key, c.enabled),
                    ..Default::default()
                });
            }
            ControlKind::Action => {
                let line = c.line.clone();
                if !line.is_empty() {
                    if !pending_line.is_empty() && line != pending_line {
                        flush(&mut out, &mut pending, &mut pending_line, &page);
                    }
                    pending_line = line;
                } else {
                    flush(&mut out, &mut pending, &mut pending_line, &page);
                }
                pending.push(BtnData {
                    label: c.label.clone(),
                    action: c.key.clone(),
                    style: plugin_host::config::ButtonStyle::as_str(c.style).into(),
                    enabled: control_enabled(body, &c.key, c.enabled),
                });
            }
        }
        // 这一轮里新加的行都归当前页。放在这里统一盖，而不是每个 push 逐处写：
        // 分支多、每支还会 push 好几行，逐处写必漏。换页时的 flush 发生在
        // row_start 之前，所以不会被误盖成新页。
        for row in out[row_start..].iter_mut() {
            row.page = page.clone();
        }
    }
    flush(&mut out, &mut pending, &mut pending_line, &pending_page);

    // 藏掉一整段之后，它两侧的分隔线会连成两条空线（分隔线不参与 key 校验，
    // 所以没法按 key 隐藏）。这里把连续的分隔线和首尾的分隔线去掉。
    let mut tidy: Vec<PanelData> = Vec::with_capacity(out.len());
    for row in out {
        if row.kind == "divider"
            && (tidy.is_empty() || tidy.last().map(|r| r.kind.as_str()) == Some("divider"))
        {
            continue;
        }
        tidy.push(row);
    }
    while tidy.last().map(|r| r.kind.as_str()) == Some("divider") {
        tidy.pop();
    }
    tidy
}

fn simple_row(kind: &str, key: &str, text: &str) -> PanelData {
    PanelData {
        kind: kind.into(),
        key: key.into(),
        text: text.into(),
        enabled: true,
        ..Default::default()
    }
}

/// 读一张盘上的图片并转成面板能直接画的 RGBA。
///
/// 返回 `None` 表示读不动或者不像图片（路径不存在、格式不支持、尺寸离谱）。
/// 调用方据此退化成一条提示行 —— 让整块面板消失比画不出图难查得多。
fn load_panel_image(path: &str) -> Option<(Vec<u8>, u32, u32)> {
    if path.is_empty() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    // 面板里最多显示两百来像素，超大图没必要整张留在内存里
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        return None;
    }
    Some((rgba.into_raw(), w, h))
}

/// 面板定时重跑：插件用 `body.repeat {action, interval_ms}` 要求宿主隔一会儿
/// 自己再点一次某个按钮。
///
/// 存在的理由是插件自己做不到：一次调用只有十几轮 need、也没有 sleep，
/// 「等用户扫码」这种跨度几十秒的事必须由宿主来催。
struct Repeat {
    plugin: String,
    action: String,
    interval_ms: u64,
    next_at: std::time::Instant,
}

/// 全局只有一个：同一时刻只会有一个插件的面板是打开的。
static PANEL_REPEAT: std::sync::Mutex<Option<Repeat>> = std::sync::Mutex::new(None);

/// 记录（或撤销）当前面板的定时重跑要求。`action` 为空即撤销。
fn set_repeat(plugin: &str, body: &Value) {
    let want = body.get("repeat");
    let action = want
        .and_then(|r| r.get("action"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    // 插件写错了也得有个边界：250ms 以下等于让 wasm 满载，一分钟以上不如用户自己点
    let interval_ms = want
        .and_then(|r| r.get("interval_ms"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .clamp(250, 60_000);
    let Ok(mut slot) = PANEL_REPEAT.lock() else {
        return;
    };
    if action.is_empty() {
        *slot = None;
        return;
    }
    // 同一个插件同一个动作：保留原来的计时，否则每次重建面板（每个动作之后
    // 都会重建）都把计时清零，间隔就永远轮不到
    if let Some(cur) = slot.as_mut() {
        if cur.plugin == plugin && cur.action == action && cur.interval_ms == interval_ms {
            return;
        }
    }
    *slot = Some(Repeat {
        plugin: plugin.to_string(),
        action,
        interval_ms,
        next_at: std::time::Instant::now() + std::time::Duration::from_millis(interval_ms),
    });
}

/// 到点就返回 `(插件 id, 动作名)` 并推进下一次；没到点返回 `None`。
///
/// 调用方（主循环的 1 秒节拍）负责确认那个插件的面板确实开着。
pub fn panel_repeat_due() -> Option<(String, String)> {
    let mut slot = PANEL_REPEAT.lock().ok()?;
    let cur = slot.as_mut()?;
    let now = std::time::Instant::now();
    if now < cur.next_at {
        return None;
    }
    cur.next_at = now + std::time::Duration::from_millis(cur.interval_ms);
    Some((cur.plugin.clone(), cur.action.clone()))
}

/// 面板关掉时停掉定时重跑：否则插件走了、动作还在后台一遍遍跑。
pub fn panel_repeat_clear() {
    if let Ok(mut slot) = PANEL_REPEAT.lock() {
        *slot = None;
    }
}

/// 拉取并合成某个插件的面板（`action` 默认 "state"）。
pub async fn build_panel(ctx: &Arc<Ctx>, id: &str) -> Result<Vec<PanelData>> {
    let Some((_dir, cfg)) = loaded_config(id) else {
        bail!(
            "{}",
            rcgui_i18n::f("找不到插件 {} 的 config.json", &[&(id)])
        );
    };
    if cfg.plugin_setting.controls.is_empty() {
        return Ok(Vec::new());
    }
    let body = match call_plugin(ctx, id, "state", Value::Null).await {
        Ok(b) => {
            apply_body(ctx, id, &b);
            b
        }
        // 取状态失败不该让面板整个消失：仍然渲染声明式控件，只是没有运行时状态
        Err(e) => json!({ "status": format!("{e:#}"), "lamp": "err" }),
    };
    // 与传给插件的同一份有效表单：界面显示的值必须等于插件实际拿到的值
    let form = effective_form(&cfg.plugin_setting, &ctx.store, id);
    let body = merge_saved_choices(&ctx.store, id, body);
    // 每次重建都刷新一次要求：插件不再要轮询时这里会把它撤掉
    set_repeat(id, &body);
    Ok(compose(&cfg.plugin_setting, &body, &form, id))
}

/// 只重算插件状态，不碰表单。
///
/// 和 [`build_panel`] 的唯一区别是不把插件回的 `values` 合并回表单：插件会规范化
/// 那些值（例如去掉站点地址末尾的 `/`），合并回去等于替用户改字、把光标顶走。
/// 用户正在输入时用这个，其余时机仍走 [`build_panel`]。
async fn build_panel_status_only(ctx: &Arc<Ctx>, id: &str) -> Option<Vec<PanelData>> {
    let (_dir, cfg) = loaded_config(id)?;
    if cfg.plugin_setting.controls.is_empty() {
        return None;
    }
    // 连状态都问不到（插件刚崩、被停用）就先不刷新：输入框里的字比状态行重要
    let body = call_plugin(ctx, id, "state", Value::Null).await.ok()?;
    apply_state(ctx, id, &body);
    let form = effective_form(&cfg.plugin_setting, &ctx.store, id);
    let body = merge_saved_choices(&ctx.store, id, body);
    set_repeat(id, &body);
    Some(compose(&cfg.plugin_setting, &body, &form, id))
}

/// 两行在界面上看起来是不是一样。
///
/// 只比画得出来的字段。`img` 不比：只有 image 行才有，重贴一次不影响输入。
fn same_row(a: &PanelRow, b: &PanelRow) -> bool {
    a.kind == b.kind
        && a.key == b.key
        && a.label == b.label
        && a.text == b.text
        && a.value == b.value
        && a.field_kind == b.field_kind
        && a.placeholder == b.placeholder
        && a.selected_index == b.selected_index
        && a.progress == b.progress
        && a.ok == b.ok
        && a.lamp == b.lamp
        && a.warning == b.warning
        && a.enabled == b.enabled
        && a.page == b.page
        && a.options.iter().eq(b.options.iter())
        && a.buttons.iter().count() == b.buttons.iter().count()
        && a.buttons.iter().zip(b.buttons.iter()).all(|(x, y)| {
            x.label == y.label
                && x.action == y.action
                && x.style == y.style
                && x.enabled == y.enabled
        })
}

/// 一行该怎么更新：要写回内容就返回它，不用动就返回 `None`。
///
/// `editing` 那一行的文字归用户。输入框显示什么全靠模型里的 `value`，这里改它
/// 等于替用户改字，光标还会跳回开头。按钮的可用性照样跟着新结果走——用户敲完
/// 地址，「测试连接」就该亮起来，这也是这个函数存在的全部理由。
fn row_after_patch(old: &PanelRow, new: &PanelRow, editing: &str) -> Option<PanelRow> {
    let mut next = new.clone();
    if !editing.is_empty() && next.key.as_str() == editing {
        next.value = old.value.clone();
        next.selected_index = old.selected_index;
    }
    if same_row(old, &next) {
        None
    } else {
        Some(next)
    }
}

/// 把新算出来的一版面贴到当前模型上，只改动真正变了的那几行。
///
/// 用 `set_row_data` 而不是换模型：换模型会让列表把所有行重造一遍，正在编辑的
/// 输入框会失焦、光标跳回开头、未上屏的输入法候选被吃掉。`editing` 那一行连
/// `value` 都不动——模型是输入框的文字来源，改它等于替用户改字。
///
/// 行结构变了（换了插件、页签增删、字段增删）就不是"贴几行"能解决的，返回
/// `false`，交给调用方整体重建。
pub fn patch_panel(ui: &crate::MainWindow, rows: &[PanelData], editing: &str) -> bool {
    let g = ui.global::<crate::PluginsG>();
    let model = panel_model();
    if model.row_count() != rows.len() {
        return false;
    }
    let wanted = pages_of(rows);
    let shown: Vec<String> = g.get_panel_pages().iter().map(|p| p.to_string()).collect();
    if shown != wanted {
        return false;
    }
    for (i, row) in rows.iter().enumerate() {
        let Some(old) = model.row_data(i) else {
            return false;
        };
        // 同一个位置换了内容，说明这已经不是同一张面板了
        if old.kind.as_str() != row.kind.as_str() || old.key.as_str() != row.key.as_str() {
            return false;
        }
        let next = row.to_slint();
        if let Some(next) = row_after_patch(&old, &next, editing) {
            model.set_row_data(i, next);
        }
    }
    true
}

// 输入框的刷新：同一时刻只跑一个，跑着的时候又来了字符就记一笔，跑完再补一次。
static REFRESH_BUSY: AtomicBool = AtomicBool::new(false);
static REFRESH_DIRTY: AtomicBool = AtomicBool::new(false);

/// 用户改了表单里的一个字段之后，把状态行和按钮可用性补上。
///
/// 每次刷新都要问一次插件（一次 WASM 调用），而打字是一串很快的按键：同一时刻
/// 只跑一个刷新，期间来的改动只记一笔，跑完再补一次，所以最后落地的那次一定是
/// 针对最新内容的。就算某次结果晚到了，`editing` 那一行的文字也读不到它——
/// 见 [`patch_panel`]。
pub async fn refresh_panel_after_edit(
    ctx: &Arc<Ctx>,
    ui: &slint::Weak<crate::MainWindow>,
    id: &str,
    editing: &str,
) {
    if REFRESH_BUSY.swap(true, Ordering::SeqCst) {
        REFRESH_DIRTY.store(true, Ordering::SeqCst);
        return;
    }
    let editing = editing.to_string();
    loop {
        REFRESH_DIRTY.store(false, Ordering::SeqCst);
        // 问插件之前先记下表单版本：回来时版本变了，这次结果说的就不是现在的内容
        let seen = form_rev();
        let rows = build_panel_status_only(ctx, id).await;
        let stale = form_rev() != seen || REFRESH_DIRTY.load(Ordering::SeqCst);
        match rows {
            None => break,
            Some(rows) => {
                if !stale {
                    let plugin = id.to_string();
                    let key = editing.clone();
                    let _ = ui.upgrade_in_event_loop(move |ui| {
                        // 用户可能已经关掉面板或换了插件，别把旧内容糊上去
                        if ui.global::<crate::PluginsG>().get_panel_plugin().as_str() != plugin {
                            return;
                        }
                        if !patch_panel(&ui, &rows, &key) {
                            apply_panel(&ui, &rows);
                        }
                    });
                }
            }
        }
        if !stale {
            break;
        }
    }
    REFRESH_BUSY.store(false, Ordering::SeqCst);
}

/// 执行面板上的一个动作按钮。
pub async fn run_action(
    ctx: &Arc<Ctx>,
    id: &str,
    action: &str,
    ui: &slint::Weak<crate::MainWindow>,
) -> Result<()> {
    let enabled = ctx
        .cfg
        .lock()
        .map(|c| c.plugin_enabled.get(id).copied().unwrap_or(false))
        .unwrap_or(false);
    if !enabled {
        bail!(
            "{}",
            rcgui_i18n::f("插件 {} 已停用，请先启用再操作", &[&(id)])
        );
    }
    let body = call_plugin(ctx, id, action, Value::Null).await?;
    if let Some((kind, msg)) = apply_body(ctx, id, &body) {
        crate::toast(ui, kind, msg);
    }
    apply_rc(ctx, ui, &body, action == "start").await?;
    Ok(())
}

/// 触发插件自启动（宿主只负责按插件的回复去连接 rclone）。
pub async fn autostart(ctx: &Arc<Ctx>, ui: &slint::Weak<crate::MainWindow>) {
    let enabled = ctx
        .cfg
        .lock()
        .map(|c| c.plugin_enabled.clone())
        .unwrap_or_default();
    let rows = scan_rows(ctx).await;
    for r in rows {
        if !r.has_panel || !r.verified {
            continue;
        }
        if !enabled.get(&r.id).copied().unwrap_or(false) {
            continue;
        }
        match call_plugin(ctx, &r.id, "autostart", Value::Null).await {
            Ok(body) => {
                if let Some((kind, msg)) = apply_body(ctx, &r.id, &body) {
                    crate::toast(ui, kind, msg);
                }
                if let Err(e) = apply_rc(ctx, ui, &body, false).await {
                    // 自动连接失败以前只写 stderr：用户看到的是「rclone 起来了但界面离线」，
                    // 完全不知道原因。这条路径必须可见。
                    eprintln!("自动连接失败: {e:#}");
                    crate::toast(ui, 2, format!("自动连接失败: {e:#}"));
                }
            }
            Err(e) => {
                // 插件抛错（wasm 校验失败、能力被拒、轮次超限…）同样不能静默：
                // 以前只有 eprintln!，用户视角就是「自动启动什么都没发生」。
                eprintln!("插件 {} 自启动失败: {e:#}", r.id);
                crate::toast(ui, 2, format!("插件 {} 自启动失败: {e:#}", r.id));
            }
        }
    }
}

/// 卸载前做一点善后：让插件自己收尾（停进程等），失败不影响删除。
pub async fn shutdown_plugin(ctx: &Arc<Ctx>, id: &str) {
    let Some((_dir, cfg)) = loaded_config(id) else {
        return;
    };
    if !cfg.entry_is_wasm() {
        return;
    }
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call_plugin(ctx, id, "shutdown", Value::Null),
    )
    .await;
    // 兜底：宿主自己登记过的子进程一律停掉
    caps::stop_plugin_procs(id);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 导入的插件设置不能把本机凭据清掉：默认导出会把 token 这类键剥掉，
    /// 若按"包里有什么就覆盖什么"去写，用户导入一次就会掉登录。
    #[test]
    fn imported_settings_keep_local_secrets_and_form() {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("rcgui-kvimport-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = KvStore::new(dir.clone());

        store
            .set("kvault", "site.token", json!("local-secret"))
            .unwrap();
        store.set("kvault", "site.host", json!("old")).unwrap();
        // 本机表单里有凭据，脱敏导出里这一项会被剥掉。
        store
            .set(
                "kvault",
                "form",
                json!({ "user": "old-user", "short_key": "local-key", "note": "keep" }),
            )
            .unwrap();

        let mut settings = Map::new();
        settings.insert("site.host".into(), json!("new"));
        settings.insert("site.token".into(), json!(""));
        settings.insert("form".into(), json!({ "user": "alice" }));
        let refs = vec![rcgui_profile::PluginRef {
            id: "kvault".into(),
            name: "K-Vault".into(),
            version: "0.1.0".into(),
            source: "builtin".into(),
            url: String::new(),
            sha256: String::new(),
            enabled: true,
            settings,
            secret_keys: vec!["short_key".to_string()],
        }];

        let touched = apply_imported_settings(&store, &refs);
        assert_eq!(touched, vec!["kvault".to_string()]);

        let all = store.get_all("kvault");
        assert_eq!(all["site.host"], json!("new"), "包里带的值要写进去");
        assert_eq!(
            all["site.token"],
            json!("local-secret"),
            "空值不能覆盖本机凭据"
        );
        assert_eq!(all["form"]["user"], json!("alice"), "表单值要跟着恢复");
        assert_eq!(
            all["form"]["short_key"],
            json!("local-key"),
            "包里没带的表单键（脱敏剥掉的凭据）必须留在本机"
        );
        assert_eq!(
            all["form"]["note"],
            json!("keep"),
            "合并而不是整体替换：包里没提到的键不能丢"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 剥离凭据时要认的键名必须来自插件自己的声明：`short_key` 这种名字
    /// 按关键词猜不出来，只有 manifest 里 `field: "password"` 认得出来。
    /// 这里直接解析随包的两个真 manifest——若测试自己编一份结构，写错了也照样过。
    #[test]
    fn declared_secret_keys_come_from_the_real_manifests() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/plugins");

        let imagehost = plugin_host::bundle::read_config_lenient(&root.join("imagehost"))
            .expect("随包的 imagehost 必须能被解析");
        assert_eq!(
            declared_secret_keys(&imagehost),
            vec!["short_key".to_string()],
            "imagehost 的 api_key 字段在 manifest 里声明成 password"
        );

        let teldrive = plugin_host::bundle::read_config_lenient(&root.join("teldrive"))
            .expect("随包的 teldrive 必须能被解析");
        assert_eq!(
            declared_secret_keys(&teldrive),
            vec!["password".to_string()],
            "teldrive 只有 Telegram 两步验证密码声明成 password"
        );
        // 机器人 token 声明的是 multiline，不在这份清单里，靠关键词剥。
        // 两条路径都得管用，否则 teldrive 的 token 会随导出走。
        assert!(!declared_secret_keys(&teldrive).contains(&"tokens".to_string()));
        assert!(rcgui_profile::bundle::is_secret_key("tokens"));
    }

    fn row(id: &str, name: &str, tags: &[&str], desc: &str) -> Row {
        Row {
            id: id.into(),
            name: name.into(),
            version: "0.1.0".into(),
            desc: desc.into(),
            loaded: true,
            enabled: true,
            kind: "package".into(),
            author: String::new(),
            entry: "main.wasm".into(),
            verified: true,
            builtin: false,
            has_panel: true,
            tags: tags.iter().map(|t| t.to_string()).collect(),
            lamp: String::new(),
            status: String::new(),
            path: String::new(),
        }
    }

    /// 检索必须能命中标签——这是用户要求「用标签而不是类型」的目的：
    /// 插件商店里按下标签就能精准找到插件，而不是按载体/类型分类。
    #[test]
    fn search_matches_tags() {
        let rows = vec![
            row(
                "onerclone",
                "一键 rclone",
                &["下载", "进程"],
                "启动本机 rclone",
            ),
            row("imagehost", "图床", &["图床", "上传"], "基于 rclone 的图床"),
        ];
        // 只出现在 tags 里、不在这两个插件的名称/id/描述里的词
        let hit = filter_rows(&rows, "进程");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].id, "onerclone");

        let hit = filter_rows(&rows, "上传");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].id, "imagehost");
    }

    #[test]
    fn search_is_case_insensitive_and_trims() {
        let rows = vec![row("onerclone", "一键 rclone", &["RCD"], "启动本机 rclone")];
        assert_eq!(filter_rows(&rows, "  RcD ").len(), 1);
        assert_eq!(filter_rows(&rows, "rclone").len(), 1);
        // 空检索词 = 不过滤
        assert_eq!(filter_rows(&rows, "   ").len(), 1);
        // 不匹配任何字段
        assert_eq!(filter_rows(&rows, "nothing-here").len(), 0);
    }

    /// 内置插件必须排在最前（列表排序是 (is_builtin, name) 的逆序 cmp）。
    #[test]
    fn builtin_rows_sort_first() {
        let mut rows = vec![
            row("zzz", "AAA 用户插件", &[], ""),
            row("onerclone", "一键 rclone", &[], ""),
        ];
        rows[1].builtin = true;
        rows.sort_by(|a, b| (!a.builtin, &a.name).cmp(&(!b.builtin, &b.name)));
        assert_eq!(rows[0].id, "onerclone");
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rcgui-plugins-test-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 单文件插件（imagehost 就是这样装着的）卸载时必须删掉 `.wasm` 本体，
    /// 而不是只删掉同名的 kv 目录 —— 那会变成「界面上没了、磁盘上还在」。
    #[test]
    fn uninstall_removes_single_file_plugin() {
        let root = tmp_dir("wasm");
        let wasm = root.join("imagehost.wasm");
        std::fs::write(&wasm, b"\0asm").unwrap();
        let kv_dir = root.join("imagehost");
        std::fs::create_dir_all(&kv_dir).unwrap();
        std::fs::write(kv_dir.join("kv.json"), b"{}").unwrap();

        let removed = remove_plugin_files(&wasm, &root, "imagehost").unwrap();

        assert_eq!(removed, wasm);
        assert!(!wasm.exists(), "wasm 本体必须被删");
        assert!(!kv_dir.exists(), "kv 目录也必须被删");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 目录型插件走 bundle::uninstall，整个包目录连同里面的 kv.json 一起消失。
    #[test]
    fn uninstall_removes_package_dir() {
        let root = tmp_dir("pkg");
        let dir = root.join("onerclone");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), b"{}").unwrap();
        std::fs::write(dir.join("kv.json"), b"{}").unwrap();

        let removed = remove_plugin_files(&dir, &root, "onerclone").unwrap();

        assert_eq!(removed, dir);
        assert!(!dir.exists());
        std::fs::remove_dir_all(&root).ok();
    }

    /// 卸载插件不能把用户填过的设置一起扔了：kv.json 要先备份到 `_removed/<id>/`。
    ///
    /// K-Vault 的站点地址、令牌、导入记录全在 `plugins/<id>/kv.json` 里，
    /// 而它和插件本体同目录 —— 直接删目录就等于让用户重装后从零配一遍。
    #[test]
    fn uninstall_keeps_a_backup_of_plugin_settings() {
        let root = tmp_dir("backup");
        let dir = root.join("kvault");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), b"{}").unwrap();
        let settings = br#"{"site":{"url":"https://kv.example","token":"t0ken"}}"#;
        std::fs::write(dir.join("kv.json"), settings).unwrap();

        remove_plugin_files(&dir, &root, "kvault").unwrap();

        assert!(!dir.exists(), "插件目录本身要删掉");
        let backup = root.join("_removed").join("kvault").join("kv.json");
        assert!(backup.is_file(), "卸载前必须留下设置备份");
        assert_eq!(std::fs::read(&backup).unwrap(), settings);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 装回来时把备份放回原位；用户已经重新填过的（live 有文件）一律不覆盖。
    #[test]
    fn restore_only_fills_the_empty_slot() {
        let root = tmp_dir("restore");
        let live_dir = root.join("kvault");
        std::fs::create_dir_all(&live_dir).unwrap();
        let backup_dir = root.join("_removed").join("kvault");
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("kv.json"), b"{\"old\":1}").unwrap();

        restore_kv_backup(&root, "kvault");
        assert_eq!(
            std::fs::read(live_dir.join("kv.json")).unwrap(),
            b"{\"old\":1}",
            "空位要用备份填上"
        );

        std::fs::write(live_dir.join("kv.json"), b"{\"new\":2}").unwrap();
        restore_kv_backup(&root, "kvault");
        assert_eq!(
            std::fs::read(live_dir.join("kv.json")).unwrap(),
            b"{\"new\":2}",
            "已有设置不能被旧备份盖掉"
        );
        assert!(backup_dir.join("kv.json").is_file(), "备份留到下次还能用");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 三条装包路径（选 zip、选文件夹、插件商店）装成功后都要恢复备份。
    ///
    /// 这是结构测试：三条路是各自独立的代码，漏掉一条，那条路装回来的插件就是空的，
    /// 用户会以为「重装一次数据就没了」。数的是源码里的调用点，不是行为。
    #[test]
    fn every_install_entry_restores_the_backup() {
        let main_src = include_str!("main.rs").replace("\r\n", "\n");
        let store_src = include_str!("store.rs").replace("\r\n", "\n");
        assert_eq!(
            main_src
                .matches("restore_backup_after_install(&outcome)")
                .count(),
            2,
            "选 zip 与选文件夹两个入口各要调一次"
        );
        assert_eq!(
            store_src
                .matches("restore_backup_after_install(&outcome)")
                .count(),
            1,
            "插件商店那条路也要调一次"
        );
    }

    /// 装回来的设置只填空位：新包自带 `kv.json`、或重装后用户已经填过，旧备份不许盖。
    ///
    /// 两个安装结果都走同一个函数：`Kept`（磁盘没动）用来验补位，`Upgraded` 用来验不覆盖。
    #[test]
    fn install_puts_the_backup_back_only_where_the_slot_is_empty() {
        let root = tmp_dir("install-restore");
        let backup_dir = root.join("_removed").join("kvault");
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("kv.json"), b"{\"site\":\"old\"}").unwrap();
        let live_dir = root.join("kvault");
        std::fs::create_dir_all(&live_dir).unwrap();

        let kept = plugin_host::package::InstallOutcome::Kept {
            id: "kvault".to_string(),
            installed: "1.0.0".to_string(),
            offered: "1.0.0".to_string(),
        };
        restore_backup_after_install_in(&root, &kept);
        assert_eq!(
            std::fs::read(live_dir.join("kv.json")).unwrap(),
            b"{\"site\":\"old\"}",
            "卸载时留下的设置要回到空位里"
        );

        // 包的 id 与目录名必须同大小写：sanitize_dir_name 只替换非法字符，不做大小写归一。
        std::fs::write(live_dir.join("kv.json"), b"{\"site\":\"new\"}").unwrap();
        let upgraded = plugin_host::package::InstallOutcome::Upgraded {
            id: "kvault".to_string(),
            from: "1.0.0".to_string(),
            to: "1.1.0".to_string(),
        };
        restore_backup_after_install_in(&root, &upgraded);
        assert_eq!(
            std::fs::read(live_dir.join("kv.json")).unwrap(),
            b"{\"site\":\"new\"}",
            "已有设置优先，旧备份不许盖"
        );
        assert!(
            backup_dir.join("kv.json").is_file(),
            "备份留着：下次恢复失败还能重来"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 声明式默认值必须真的进到传给插件的 form 里。
    ///
    /// 这是「界面上用户名 gui 显示得好好的、插件却收到空值」那个 bug 的根因：
    /// 插件据此启动了**无鉴权**的 rclone，除 core/version 外全部接口 403，
    /// 5 项自动恢复（挂载 T:/Z:/E:、webdav 8080/8081）全失败。
    #[test]
    fn effective_form_merges_declared_defaults() {
        let dir = tmp_dir("form");
        let store = KvStore::new(dir.clone());
        let setting: PluginSetting = serde_json::from_value(json!({
            "controls": [
                {"kind": "field", "key": "rc_user", "label": "用户名", "field": "text", "default": "gui"},
                {"kind": "field", "key": "port", "label": "端口", "field": "number", "default": "5572"},
                {"kind": "field", "key": "no_auth", "label": "本地不校验", "field": "bool", "default": "false"},
                {"kind": "field", "key": "exe", "label": "程序路径", "field": "path"},
                {"kind": "status", "key": "conn", "label": "运行状态", "lamp": true}
            ]
        }))
        .unwrap();

        // ① 什么都没存过：拿到全部默认值，且默认值绝不落盘
        let f = effective_form(&setting, &store, "onerclone");
        assert_eq!(f.get("rc_user").unwrap(), "gui");
        assert_eq!(f.get("port").unwrap(), "5572");
        assert_eq!(f.get("no_auth").unwrap(), "false");
        assert!(!f.contains_key("exe"), "没有默认值的字段不该凭空造键");
        assert!(
            form_of(&store, "onerclone").is_empty(),
            "默认值不能写回磁盘"
        );

        // ② 用户填过：用户值优先，其余字段仍走默认值
        store
            .set(
                "onerclone",
                "form",
                json!({"rc_user": "alice", "exe": "C:\\rclone.exe"}),
            )
            .unwrap();
        let f = effective_form(&setting, &store, "onerclone");
        assert_eq!(f.get("rc_user").unwrap(), "alice");
        assert_eq!(f.get("exe").unwrap(), "C:\\rclone.exe");
        assert_eq!(f.get("port").unwrap(), "5572");

        // ③ 空串按「未填」处理，与面板渲染的兜底语义一致（显示什么就传什么）
        store
            .set("onerclone", "form", json!({"rc_user": ""}))
            .unwrap();
        let f = effective_form(&setting, &store, "onerclone");
        assert_eq!(f.get("rc_user").unwrap(), "gui");

        // ④ 控件没声明、form 里已有的键原样带出去（插件 values 回写、自定义字段）
        store.set("onerclone", "form", json!({"extra": 7})).unwrap();
        let f = effective_form(&setting, &store, "onerclone");
        assert_eq!(f.get("extra").unwrap(), &json!(7));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 文案里还有没有中日韩汉字。
    fn has_cjk(s: &str) -> bool {
        s.chars().any(|c| ('一'..='鿿').contains(&c))
    }

    /// 英文界面下，随包插件的整张设置面板不该出现中文。
    ///
    /// 插件**自带**译文：`config.json` 的展示字段写成 `{"zh": …, "en": …}`，
    /// 宿主在解析时按当前语言挑一条（`plugin_host::config::pick_localized`）。
    /// 所以这里先把语言切成英文再读 config.json，然后拿真实配置走一遍 `compose`
    /// 逐字段检查——比逐个函数单测更接近上屏效果。
    #[test]
    fn shipped_panel_is_english_in_en_mode() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/plugins");
        let mut checked = 0usize;
        let mut bad: Vec<String> = Vec::new();
        let mut missing: Vec<String> = Vec::new();

        // 随包插件由 scripts/fetch_plugins.ps1 抓取，抓过的目录才是可查的；
        // 写死插件名单会让"没抓到的插件"看起来像"英文没问题"。
        let mut ids: Vec<String> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&root) {
            for e in rd.flatten() {
                let dir = e.path();
                if !dir.is_dir() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_string();
                if dir.join("config.json").is_file() {
                    ids.push(name);
                } else {
                    missing.push(name);
                }
            }
        }
        ids.sort();
        missing.sort();
        if !missing.is_empty() {
            eprintln!(
                "跳过没有 config.json 的随包插件目录：{}",
                missing.join(", ")
            );
        }

        for id in &ids {
            let dir = root.join(id);
            // 语言是进程级全局量：读 config.json 和合面板时都要在英文下，
            // 一次持锁做完，别让并行用例把语言切回中文。
            let panels = {
                let _lang = crate::test_lang::use_lang(rcgui_i18n::Lang::En);
                let cfg = bundle::read_config_lenient(&dir)
                    .unwrap_or_else(|| panic!("读不到随包插件 {id} 的 config.json"));
                compose(&cfg.plugin_setting, &json!({}), &Map::new(), id)
            };

            assert!(!panels.is_empty(), "{id}: 面板一行都没合成出来");
            for p in &panels {
                // `value` 是数据（用户填的路径、勾选状态等），不参与翻译。
                for (field, text) in [
                    ("label", &p.label),
                    ("text", &p.text),
                    ("placeholder", &p.placeholder),
                ] {
                    if has_cjk(text) {
                        bad.push(format!("{id}.{field} = {text}"));
                    }
                }
                for opt in &p.options {
                    checked += 1;
                    if has_cjk(opt) {
                        bad.push(format!("{id}.option = {opt}"));
                    }
                }
                for b in &p.buttons {
                    checked += 1;
                    if has_cjk(&b.label) {
                        bad.push(format!("{id}.button = {}", b.label));
                    }
                }
                checked += 1;
            }
        }
        assert!(bad.is_empty(), "英文模式下仍有中文：\n{}", bad.join("\n"));
        assert!(
            checked > 0,
            "一个随包插件的面板都没检查到，这条测试等于没跑（assets/plugins 里没有 config.json）"
        );
    }

    #[test]
    fn panel_dump_hides_credentials_but_keeps_shape() {
        // 这条输出会被整段贴进聊天窗口：值里的凭据必须看不到，但"填了没填、
        // 有几个字、有哪些按钮"这些排查信息要留着。
        let rows = vec![
            PanelData {
                kind: "input".into(),
                key: "site.token".into(),
                label: "Token".into(),
                value: "tk_live_9f8e7d6c5b4a".into(),
                field_kind: "password".into(),
                ..Default::default()
            },
            PanelData {
                kind: "input".into(),
                key: "site.pass".into(),
                label: "密码".into(),
                // 键名本身就够敏感，即使 field_kind 没标 password 也要遮
                value: "hunter2".into(),
                field_kind: "text".into(),
                ..Default::default()
            },
            PanelData {
                kind: "text".into(),
                key: "status".into(),
                text: {
                    let mut url =
                        reqwest::Url::parse("https://example.invalid/x?token=abc123").unwrap();
                    url.set_username("alice").unwrap();
                    url.set_password(Some("pw")).unwrap();
                    format!("已保存 {url}")
                },
                value: {
                    let mut url = reqwest::Url::parse("https://example.invalid/y").unwrap();
                    url.set_username("bob").unwrap();
                    url.set_password(Some("pw2")).unwrap();
                    url.to_string()
                },
                ..Default::default()
            },
            PanelData {
                kind: "input".into(),
                key: "site.user".into(),
                label: "用户".into(),
                value: "alice".into(),
                field_kind: "text".into(),
                ..Default::default()
            },
        ];
        let out = dump_rows_text(&rows);
        for leaked in [
            "tk_live_9f8e7d6c5b4a",
            "hunter2",
            "alice:pw",
            "bob:pw2",
            "abc123",
        ] {
            assert!(!out.contains(leaked), "调试输出里漏了 {leaked}：\n{out}");
        }
        // 形状信息还在
        assert!(out.contains("site.token"), "{out}");
        assert!(out.contains("••••（20 字符）"), "{out}");
        assert!(out.contains("••••（7 字符）"), "{out}");
        assert!(out.contains("site.user"), "{out}");
        assert!(out.contains("\"alice\""), "用户名不是秘密，要留着：\n{out}");
        assert!(out.contains("-- total 4 rows"), "{out}");
    }

    /// 造几行带页名的面板行：`pages` 里每个名字一行，顺序即页签顺序。
    fn paged(pages: &[&str]) -> Vec<PanelData> {
        pages
            .iter()
            .map(|p| PanelData {
                kind: "text".into(),
                key: format!("k.{p}"),
                page: (*p).into(),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn reopen_capture_must_happen_before_the_panel_is_cleared() {
        // 这就是 `Cmd::PluginPanelOpen` 的真实顺序：读状态 → 清空 → 建行 → 还原。
        // 清空之后 `panel-page` 是空串，此时再 capture 就什么都没记住，只能回第一页；
        // 所以这条测试同时钉住"先记后清"的必要性和还原结果。
        let rows = paged(&["基础", "高级"]);
        let before = PanelReopen::capture("com.example.kvault", "高级");
        assert_eq!(before.resolve("com.example.kvault", &rows), "高级");

        // 反例：清空之后才记（等于没记），结果退回第一页。
        let after_clear = PanelReopen::capture("com.example.kvault", "");
        assert_eq!(after_clear.resolve("com.example.kvault", &rows), "基础");
    }

    #[test]
    fn reopen_keeps_page_for_the_same_plugin() {
        let rows = paged(&["基础", "高级", "关于"]);
        let before = PanelReopen::capture("com.example.kvault", "关于");
        assert_eq!(before.resolve("com.example.kvault", &rows), "关于");
    }

    #[test]
    fn reopen_resets_for_a_different_plugin_even_with_the_same_page_name() {
        // 两个插件都声明了"高级"：换插件必须回第一页，不能停在用户没点过的页上。
        let rows = paged(&["基础", "高级"]);
        let before = PanelReopen::capture("com.example.imagehost", "高级");
        assert_eq!(before.resolve("com.example.teldrive", &rows), "基础");
    }

    #[test]
    fn reopen_resets_when_the_page_no_longer_exists() {
        // 插件改了 pages 声明：旧页没了，退回第一页，而不是留一个筛不出任何行的页名。
        let rows = paged(&["连接", "上传"]);
        let before = PanelReopen::capture("com.example.kvault", "高级");
        assert_eq!(before.resolve("com.example.kvault", &rows), "连接");
    }

    #[test]
    fn reopen_without_any_page_clears_the_page() {
        let rows = vec![PanelData {
            kind: "text".into(),
            key: "status".into(),
            ..Default::default()
        }];
        let before = PanelReopen::capture("com.example.kvault", "高级");
        assert_eq!(before.resolve("com.example.kvault", &rows), "");
    }

    fn panel_row(key: &str, value: &str, enabled: bool) -> PanelRow {
        PanelData {
            kind: "field".into(),
            key: key.into(),
            value: value.into(),
            enabled,
            ..Default::default()
        }
        .to_slint()
    }

    /// 用户在「站点地址」里敲字：文字归用户，按钮可用性归插件。
    ///
    /// 0.3.1 的毛病就是这条规则没落地。不刷新，按钮永远是灰的；整版重建，正在敲
    /// 的字被吞回去。这条测试要求两件事同时成立。
    #[test]
    fn typing_keeps_its_text_while_the_test_button_turns_on() {
        let old = panel_row("base", "https://vault.example.com", false);
        // 用户又敲了一个字符，插件这时才算出来「能测了」
        let new = panel_row("base", "https://vault.example.com/", true);

        let patch = row_after_patch(&old, &new, "base").expect("按钮状态变了，这一行必须更新");

        assert_eq!(
            patch.value.as_str(),
            "https://vault.example.com",
            "正在编辑的输入框，文字只能来自用户"
        );
        assert!(patch.enabled, "地址填上了，控件要跟着变成可用");
    }

    /// 什么都没变就别写：每写一行界面都要重画，白画会打断输入法候选。
    #[test]
    fn an_unchanged_field_is_not_rewritten() {
        let old = panel_row("base", "https://vault.example.com", true);

        assert!(
            row_after_patch(&old, &old.clone(), "base").is_none(),
            "刷新结果和当前行一样，就不该动它"
        );
    }

    /// 用户编辑的是地址，别的行不能被冻住：插件换了内容就得显示新内容。
    #[test]
    fn rows_other_than_the_one_being_edited_take_the_new_text() {
        let old = panel_row("dav_url", "https://old.example.com/dav", false);
        let new = panel_row("dav_url", "https://vault.example.com/dav", true);

        let patch = row_after_patch(&old, &new, "base").expect("内容变了就要更新");

        assert_eq!(
            patch.value.as_str(),
            "https://vault.example.com/dav",
            "没在编辑的行按插件的说法显示"
        );
        assert!(patch.enabled);
    }

    /// 下拉框的选中项也归用户：刷新回来不能把刚选的项拨回存档里的那个。
    #[test]
    fn a_select_keeps_the_option_the_user_just_picked() {
        let mut old = panel_row("storage", "", true);
        old.selected_index = 2; // 用户刚点了第三项
        let mut new = panel_row("storage", "", true);
        new.selected_index = 0; // 插件照存档说第一项
        new.enabled = false; // 但这一行这会儿不该能点

        let patch = row_after_patch(&old, &new, "storage").expect("可用性变了要更新");

        assert_eq!(patch.selected_index, 2, "选中项是用户的手，不是插件的存档");
        assert!(!patch.enabled, "可用性照样跟着新结果走");
    }

    /// 每个字符都要让表单版本 +1：「这次结果是不是过期了」全靠它判断。
    ///
    /// 少了这一步，晚到的旧结果会被当成最新的贴上去，用户就会看到自己刚删掉的
    /// 地址又冒出来、按钮又变回灰色。
    #[test]
    fn every_keystroke_moves_the_form_version() {
        let root = tmp_dir("formrev");
        let store = KvStore::new(root.clone());

        let before = form_rev();
        set_form_field(&store, "kvault", "base", "https://vault.example.com");
        let once = form_rev();
        set_form_field(&store, "kvault", "base", "https://vault.example.com/");
        let twice = form_rev();

        assert!(once > before, "第一个字符就该让在途的刷新作废");
        assert!(twice > once, "每次编辑都要单独记一次");

        let form = form_of(&store, "kvault");
        assert_eq!(
            form.get("base").and_then(|v| v.as_str()),
            Some("https://vault.example.com/"),
            "表单里留的是最后一次敲进去的内容"
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
