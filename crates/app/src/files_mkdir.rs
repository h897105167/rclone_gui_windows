use std::{sync::Arc, time::Duration};

use rcgui_rc::{ListEntry, RcClient, RcErrorKind};
use serde_json::Value;
use slint::{ComponentHandle, Weak};

use crate::{
    file_rows, files_pos, join_path, read_ui, remote_write_blocked, set_file_entries, toast,
    toast_ui, unique_dir_name, Ctx, FilesG, MainWindow, NavG,
};

async fn native_s3(client: &RcClient, remote: &str) -> bool {
    // Only the named remote's native type matters, not an alias or plugin label.
    tokio::time::timeout(Duration::from_secs(5), client.config_get(remote))
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|params| params.get("type").and_then(Value::as_str) == Some("s3"))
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

#[derive(Debug)]
struct Created {
    name: String,
    entries: Vec<ListEntry>,
    s3_marker: bool,
}

/// The file page calls this after checking that no plugin owns the remote.
async fn create_folder(
    client: &RcClient,
    remote: &str,
    path: &str,
    base_name: &str,
    current: impl Fn() -> bool,
) -> Result<Created, String> {
    let disconnected = || rcgui_i18n::t("连接已变更，创建操作已取消。").to_string();
    if !current() {
        return Err(disconnected());
    }
    let s3 = native_s3(client, remote).await;
    if s3 && path.trim_matches('/').is_empty() {
        return Err(
            rcgui_i18n::t("S3 远程的根目录用于列出桶。请先打开一个桶，再新建文件夹。").into(),
        );
    }
    let fs = format!("{remote}:");
    let existing = list_parent(client, &fs, path)
        .await
        .map_err(|e| rcgui_i18n::f("无法检查目录内容: {}", &[&e]))?;
    let existing = existing.into_iter().map(|e| e.name).collect::<Vec<_>>();
    let name = unique_dir_name(base_name, &existing);
    let target = join_path(path, &name);
    let mkdir_fs = if s3 {
        if remote.contains([',', ':', '=']) {
            return Err(rcgui_i18n::t("此 S3 远程名称无法安全地应用单次目录标记设置。").into());
        }
        // The ordinary listing has already verified the bucket. The overridden fs
        // has a separate cache, so forbid bucket creation even on a cold cache.
        format!("{remote},directory_markers=true,no_check_bucket=true:")
    } else {
        fs.clone()
    };
    if !current() {
        return Err(disconnected());
    }
    match tokio::time::timeout(Duration::from_secs(30), client.mkdir(&mkdir_fs, &target)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) if e.kind == RcErrorKind::Timeout => {
            return Err(unverified(&target, &e.describe()))
        }
        Ok(Err(e)) if s3 => {
            return Err(rcgui_i18n::f(
                "无法写入 S3 空文件夹标记：{}",
                &[&e.describe()],
            ));
        }
        Ok(Err(e)) => return Err(rcgui_i18n::f("创建失败: {}", &[&e.describe()])),
        Err(_) => return Err(unverified(&target, rcgui_i18n::t("请求超时"))),
    }
    if !current() {
        return Err(unverified(&target, rcgui_i18n::t("连接已变更")));
    }
    // Verify the unmodified remote, the same one used by browsing and deleting.
    let entries = list_parent(client, &fs, path)
        .await
        .map_err(|e| unverified(&target, &e))?;
    if !listed_directory(&entries, &name) {
        let msg = if s3 {
            "目录未出现：{}。请检查 S3 服务是否支持目录标记及对象写入权限。"
        } else {
            "目录未出现：{}。后端可能不保留空目录。"
        };
        return Err(rcgui_i18n::f(msg, &[&target]));
    }
    Ok(Created {
        name,
        entries,
        s3_marker: s3,
    })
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
    let Created {
        name,
        entries,
        s3_marker,
    } = match create_folder(
        &client,
        &remote,
        &path,
        rcgui_i18n::t("新建文件夹"),
        current,
    )
    .await
    {
        Ok(created) => created,
        Err(e) => {
            toast(ui, 2, e);
            return;
        }
    };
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
        if !rc.is_live() || rc.epoch() != epoch {
            return;
        }
        let g = ui.global::<FilesG>();
        let target = join_path(&path, &name);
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
        let text = if s3_marker {
            "已创建 S3 空文件夹：{}（使用目录标记，未修改远程设置）"
        } else {
            "文件夹已创建：{}"
        };
        toast_ui(&ui, 1, rcgui_i18n::f(text, &[&target]));
    });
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

    #[tokio::test]
    #[ignore = "requires the isolated S3 and rclone fixtures in Windows CI"]
    async fn file_browser_creates_s3_empty_folder() {
        assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        let endpoint = std::env::var("RCGUI_S3_TEST_RC").unwrap();
        let url = reqwest::Url::parse(&endpoint).unwrap();
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert!(url.port().is_some());
        let client = RcClient::new(endpoint, None, None);
        let remote = std::env::var("RCGUI_S3_TEST_REMOTE").unwrap();
        assert_eq!(remote, "off");
        let before = client.config_get(&remote).await.unwrap();
        assert!(!before.contains_key("directory_markers"));
        let folder = "rcgui-app-empty";
        assert!(create_folder(&client, &remote, "", folder, || true)
            .await
            .is_err());
        let created = create_folder(&client, &remote, "markers-off", folder, || true)
            .await
            .unwrap();
        assert_eq!(created.name, folder);
        assert!(created.s3_marker);
        assert!(listed_directory(&created.entries, folder));
        assert_eq!(client.config_get(&remote).await.unwrap(), before);
    }
}
