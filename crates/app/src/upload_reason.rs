//! 把上传失败的一句 rclone 原文，翻成用户能动手的话。
//!
//! rclone 只说「失败」，说不出失败的是哪一层。`405 Method Not Allowed` 在 AList
//! 这类聚合网盘上几乎总是「这层目录是只读的」：要么挂载没开可写，要么背后的
//! 网盘驱动压根不支持 WebDAV 写入。原文照抄给用户，他只会以为是自己机器出了问题，
//! 于是重装、换网络、换目录，全都不对症。
//!
//! 这里只做翻译，不做重试、不改请求：服务端明确拒绝了，客户端再试一百次也是 405。

/// 给一次上传失败配一句能照做的说明。
///
/// `remote` 是用户看到的远程名，用来指明是哪一头拒绝的；`err` 是失败本身，认不出来
/// 的照原样返回——原文里往往带着状态码和路径，删掉反而更难查。收 `Display` 而不是
/// `&str`，因为调用点拿到的是 `RcError`：它的 Display 形如 `operations/copyfile: 原文`，
/// 既保留了服务端原话，也说清是哪一步失败的。`?Sized` 是给字面量留的口子：直接传
/// `"…"` 时推断出的类型是没有大小的 `str`，不加这一条连字符串常量都传不进来。
pub fn explain(remote: &str, err: &(impl std::fmt::Display + ?Sized)) -> String {
    let err = err.to_string();
    let lower = err.to_lowercase();
    let who = if remote.is_empty() {
        rcgui_i18n::t("服务器").to_string()
    } else {
        remote.to_string()
    };
    // 只读的判据是「服务端自己说这是只读的 / 不让 PUT」，不是某个固定状态码：
    // AList 有的版本回 405，有的驱动包装成 403，两者对用户是同一件事。
    if lower.contains("read-only") || lower.contains("not allowed") {
        let code = if lower.contains("405") {
            "405"
        } else if lower.contains("403") {
            "403"
        } else {
            "拒绝"
        };
        return rcgui_i18n::f(
            "{} 拒绝接收这次上传（{}）：服务端把这个位置当成只读。AList 请在网页端打开该挂载的可写开关；如果这个网盘本身不支持 WebDAV 写入，只能在 AList 里改用它的上传接口。",
            &[&who, &code],
        );
    }
    if lower.contains("507") || lower.contains("insufficient storage") {
        return rcgui_i18n::f("{} 拒绝了这次上传：服务端空间不足（507）。", &[&who]);
    }
    err
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_only_endpoint_says_which_one_and_what_to_flip() {
        let msg = explain(
            "alist",
            "unchunked simple update failed: Method PUT is not allowed: this WebDAV endpoint is read-only.: 403 Forbidden",
        );
        assert!(
            msg.contains("403"),
            "认出来的失败要带上服务端给的状态码，用户才好搜：{msg}"
        );
        assert!(msg.contains("alist"), "得说清是哪条远程拒绝的：{msg}");
        assert!(
            msg.contains("只读"),
            "要说清是服务端只读，不是本机出错：{msg}"
        );
        assert!(msg.contains("AList"), "要给出能照做的下一步：{msg}");
    }

    #[test]
    fn a_full_disk_is_named_as_a_full_disk() {
        let msg = explain("alist", "507 Insufficient Storage");
        assert!(msg.contains("空间不足"), "{msg}");
        assert!(msg.contains("alist"), "{msg}");
    }

    #[test]
    fn an_unknown_failure_is_left_exactly_as_it_was() {
        let original = "connection reset by peer";
        assert_eq!(explain("alist", original), original);
    }

    #[test]
    fn a_missing_remote_name_falls_back_to_a_neutral_word() {
        assert!(explain("", "405 Method Not Allowed").contains("服务器"));
    }

    /// 调用点拿到的是 `RcError`。认不出的失败要原样透传，且不能把方法名吃掉——
    /// 报错里少了 `operations/copyfile`，用户和日志都少一条线索。
    #[test]
    fn a_typed_error_keeps_the_method_name() {
        let err = rcgui_rc::RcError::new(
            rcgui_rc::RcErrorKind::Api,
            "operations/copyfile",
            "connection reset by peer",
        );
        let msg = explain("alist", &err);
        assert!(msg.contains("operations/copyfile"), "{msg}");
        assert!(msg.contains("connection reset by peer"), "{msg}");
    }
}
