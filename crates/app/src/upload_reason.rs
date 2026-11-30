//! 把上传失败的一句 rclone 原文，翻成用户能动手的话。
//!
//! 难点是别把话说得比证据更满。`405 Method Not Allowed` 只说明「服务端拒了这个写入
//! 方法」，不说明为什么：可能是背后的存储驱动不支持写入，可能是目录没有写权限，
//! 也可能只是这一层聚合网关把它自己的失败统一包装成了 405。所以这里只在服务端
//! 字面说了只读时才说只读，其余 405 一律给条件式的中立判断，并把服务端原话与状态码
//! 一起留在句尾——用户拿原文去搜，比拿我们的猜测去搜有用得多。
//!
//! 这里只做翻译，不做重试、不改请求：服务端明确拒绝了，客户端再试一百次也是同一个
//! 结果；绕过服务端权限更不该做。

/// 给一次上传失败配一句能照做的说明。
///
/// `remote` 是用户看到的远程名，用来指明是哪一头拒绝的，空串则说「服务器」。
/// 认不出的失败原样返回：原文里往往带着状态码和路径，删掉反而更难查。
///
/// 收 `Display` 而不是 `&str`，因为调用点拿到的是 `RcError`，它的 Display 形如
/// `operations/copyfile: 原文`，既保留了服务端原话，又说清是哪一步失败的。`?Sized`
/// 是给字面量留的口子：直接传 `"…"` 时推断出的类型是没有大小的 `str`。
pub fn explain(remote: &str, err: &(impl std::fmt::Display + ?Sized)) -> String {
    let raw = err.to_string();
    let lower = raw.to_lowercase();
    let who = if remote.is_empty() {
        rcgui_i18n::t("服务器").to_string()
    } else {
        remote.to_string()
    };
    let code = status_code(&lower);
    // 判据是服务端自己说了只读。只出现 405 不算：那是「方法被拒」，原因另说。
    if says_read_only(&lower) {
        return rcgui_i18n::f(
            "{} 拒绝写入这个位置（{}）：服务端把这个位置标成只读。请检查该目录的写入权限，或改用可写的目录。服务端原话：{}",
            &[&who, &code, &raw],
        );
    }
    if lower.contains("507")
        || lower.contains("insufficient storage")
        || lower.contains("no space left")
    {
        return rcgui_i18n::f(
            "{} 拒绝了这次上传（507，空间不足）。服务端原话：{}",
            &[&who, &raw],
        );
    }
    if method_refused(&lower) {
        return rcgui_i18n::f(
            "{} 拒绝了这次上传（{}）：目标 WebDAV 或它背后的存储没有接受这个写入方法。常见原因是存储驱动不支持写入、目录权限不足，或服务端只接受它自己的上传方式；具体原因要看服务端日志或该存储的说明。服务端原话：{}",
            &[&who, &code, &raw],
        );
    }
    raw
}

/// 服务端在原文里给的状态码，没有就用「被拒」占位。
fn status_code(lower: &str) -> String {
    for code in [
        "401", "403", "405", "409", "412", "413", "423", "500", "501", "502", "503", "507",
    ] {
        if lower.contains(code) {
            return code.to_string();
        }
    }
    rcgui_i18n::t("被拒").to_string()
}

/// 服务端字面说自己是只读吗。
///
/// 只认服务端自己的措辞；不把 `permission denied` 之类通用拒绝算进来，那可能是
/// 令牌权限、目录 ACL，或别的与只读无关的原因。
fn says_read_only(lower: &str) -> bool {
    [
        "read-only",
        "read only",
        "readonly",
        "not writable",
        "write-protected",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

/// 服务端明确说这个写入方法不被接受吗。
fn method_refused(lower: &str) -> bool {
    [
        "405",
        "method not allowed",
        "not allowed",
        "method not supported",
        "not implemented",
        "501",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 服务端自己写了只读，才说只读；且不再替某个具体产品发指令。
    #[test]
    fn an_endpoint_that_says_read_only_is_reported_as_read_only() {
        let raw = "unchunked simple update failed: Method PUT is not allowed: this WebDAV endpoint is read-only.: 403 Forbidden";
        let msg = explain("webdav", raw);
        assert!(msg.contains("403"), "要带上服务端给的状态码：{msg}");
        assert!(msg.contains("只读"), "服务端说了只读才说只读：{msg}");
        assert!(msg.contains("webdav"), "得说清是哪条远程拒绝的：{msg}");
        assert!(msg.contains(raw), "服务端原话要留着：{msg}");
    }

    /// 光有 405 不能断言只读，也不能替用户猜是哪一家的开关。
    #[test]
    fn a_bare_405_does_not_claim_read_only() {
        let raw = "unchunked simple update failed: method not allowed: 405 Method Not Allowed";
        let msg = explain("alist", raw);
        assert!(msg.contains("405"), "状态码要留着：{msg}");
        assert!(
            !msg.contains("只读"),
            "405 只说明方法被拒，不能断言只读：{msg}"
        );
        assert!(msg.contains(raw), "服务端原话要留着：{msg}");
        assert!(
            msg.contains("服务端日志") || msg.contains("存储"),
            "要指出该往哪查，而不是断定原因：{msg}"
        );
    }

    /// 文案不能只对某一家产品的界面成立。
    #[test]
    fn the_wording_does_not_assume_one_product() {
        for raw in [
            "405 Method Not Allowed",
            "this WebDAV endpoint is read-only",
            "507 Insufficient Storage",
        ] {
            let msg = explain("nas", raw);
            assert!(!msg.contains("AList"), "不该出现某家产品名：{msg}");
            assert!(msg.contains("nas"), "要说是哪条远程：{msg}");
        }
    }

    /// 507 也要保留原文：是不是空间不足，用户得能自己核对。
    #[test]
    fn a_full_disk_keeps_the_original_text() {
        let raw = "507 Insufficient Storage";
        let msg = explain("alist", raw);
        assert!(msg.contains("空间不足"), "{msg}");
        assert!(msg.contains(raw), "原文要留着：{msg}");
    }

    /// 认不出的失败不加工。
    #[test]
    fn an_unknown_failure_is_left_exactly_as_it_was() {
        let raw = "connection reset by peer";
        assert_eq!(explain("alist", raw), raw);
    }

    /// 通用权限拒绝不算只读：可能只是令牌没这个目录的权限。
    #[test]
    fn a_permission_denial_is_not_called_read_only() {
        let msg = explain("alist", "403 Forbidden: permission denied");
        assert!(!msg.contains("只读"), "{msg}");
    }

    /// 没有远程名时用中性说法。
    #[test]
    fn a_missing_remote_name_falls_back_to_a_neutral_word() {
        assert!(explain("", "405 Method Not Allowed").contains("服务器"));
    }

    /// 调用点拿到的是 `RcError`：认不出的失败要原样透传，且不能把方法名吃掉——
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
