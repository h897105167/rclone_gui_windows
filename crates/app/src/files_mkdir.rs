use std::{sync::Arc, time::Duration};

use rcgui_rc::{ListEntry, RcClient};
use serde_json::Value;
use slint::{ComponentHandle, Weak};

use crate::{
    file_rows, files_pos, join_path, read_ui, remote_write_blocked, set_file_entries, toast,
    toast_ui, unique_dir_name, Ctx, FilesG, MainWindow, NavG,
};

async fn native_s3(client: &RcClient, remote: &str) -> bool {
    // 只用单条远程的原生类型，不用显示名或插件的 base_type，不记录配置内容。
    tokio::time::timeout(Duration::from_secs(5), client.config_get(remote))
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|p| p.get("type").and_then(Value::as_str) == Some("s3"))
}

async fn list_parent(client: &RcClient, fs: &str, path: &str) -> Result<Vec<ListEntry>, String> {
    tokio::time::timeout(Duration::from_secs(15), client.list(fs, path, None))
        .await
        .map_err(|_| rcgui_i18n::t("请求超时").to_string())?
        .map_err(|e| e.describe())
}

fn listed_directory(entries: &[ListEntry], name: &str) -> bool {
    entries
        .iter()
        .any(|entry| entry.is_dir && entry.name == name)
}

fn unverified(target: &str, reason: &str) -> String {
    rcgui_i18n::f(
        "已请求创建 {}，但无法确认结果：{}。请刷新后再重试。",
        &[&target, &reason],
    )
}

pub(crate) async fn create(
    ctx: &Arc<Ctx>,
    ui: &Weak<MainWindow>,
    remote: String,
    path: String,
    seq: i32,
    epoch: u64,
) {
    let current = || ctx.rc.is_live() && ctx.rc.epoch() == epoch;
    if remote.is_empty() || !current() {
        toast(ui, 2, rcgui_i18n::t("未连接"));
        return;
    }
    let Ok(_creating) = ctx.files_mkdir.try_lock() else {
        toast(ui, 2, rcgui_i18n::t("正在创建文件夹，请稍候。"));
        return;
    };
    if let Some(msg) = remote_write_blocked(ctx, &remote).await {
        toast(ui, 2, msg);
        return;
    }
    let client = ctx.rc.client().await;
    if !current() {
        return;
    }
    if path.is_empty() && native_s3(&client, &remote).await {
        toast(
            ui,
            2,
            rcgui_i18n::t("S3 远程的根目录用于列出桶。请先打开一个桶，再新建文件夹。"),
        );
        return;
    }
    let fs = format!("{remote}:");
    let existing = match list_parent(&client, &fs, &path).await {
        Ok(entries) => entries.into_iter().map(|e| e.name).collect::<Vec<_>>(),
        Err(e) => {
            toast(ui, 2, rcgui_i18n::f("无法检查目录内容: {}", &[&e]));
            return;
        }
    };
    let name = unique_dir_name(rcgui_i18n::t("新建文件夹"), &existing);
    let target = join_path(&path, &name);
    if !current() {
        toast(ui, 2, rcgui_i18n::t("连接已变更，创建操作已取消。"));
        return;
    }
    match tokio::time::timeout(Duration::from_secs(30), client.mkdir(&fs, &target)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) if e.kind == rcgui_rc::RcErrorKind::Timeout => {
            toast(ui, 2, unverified(&target, &e.describe()));
            return;
        }
        Ok(Err(e)) => {
            toast(ui, 2, rcgui_i18n::f("创建失败: {}", &[&e.describe()]));
            return;
        }
        Err(_) => {
            toast(ui, 2, unverified(&target, rcgui_i18n::t("请求超时")));
            return;
        }
    }
    match list_parent(&client, &fs, &path).await {
        Ok(entries) if listed_directory(&entries, &name) => {
            let sort = read_ui(ui, |u| {
                let g = u.global::<FilesG>();
                (g.get_sort_key().to_string(), g.get_sort_desc())
            })
            .await;
            let rows = sort
                .as_ref()
                .map(|(key, desc)| file_rows(&entries, key, *desc));
            let rc = ctx.rc.clone();
            let _ = ui.upgrade_in_event_loop(move |ui| {
                let g = ui.global::<FilesG>();
                if !rc.is_live() || rc.epoch() != epoch {
                    return;
                }
                if ui.global::<NavG>().get_idx() == 1
                    && g.get_seq() == seq
                    && !g.get_loading()
                    && sort == Some((g.get_sort_key().to_string(), g.get_sort_desc()))
                    && files_pos(&ui) == (remote, path)
                {
                    if let Some(rows) = rows {
                        let selected = rows
                            .iter()
                            .position(|r| r.is_dir && r.name.as_str() == name);
                        set_file_entries(&ui, rows);
                        g.set_listed(true);
                        g.set_list_error(false);
                        g.set_sel(selected.map_or(-1, |idx| idx as i32));
                    }
                }
                toast_ui(&ui, 1, rcgui_i18n::f("文件夹已创建：{}", &[&target]));
            });
        }
        Ok(_) if current() => {
            let message = if !path.is_empty() && native_s3(&client, &remote).await {
                "目录未出现：{}。S3 不保留空前缀。请在远程高级选项中启用 directory_markers 后刷新或重试。"
            } else {
                "目录未出现：{}。后端可能不保留空目录。"
            };
            if current() {
                toast(ui, 2, rcgui_i18n::f(message, &[&target]));
            }
        }
        Err(e) if current() => toast(ui, 2, unverified(&target, &e)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_requires_a_directory_with_the_exact_name() {
        let mut entry = ListEntry {
            name: "新建文件夹".into(),
            ..Default::default()
        };
        assert!(!listed_directory(&[], &entry.name));
        assert!(!listed_directory(std::slice::from_ref(&entry), &entry.name));
        entry.is_dir = true;
        assert!(!listed_directory(
            std::slice::from_ref(&entry),
            "新建文件夹 (1)"
        ));
        assert!(listed_directory(std::slice::from_ref(&entry), &entry.name));
    }
}
