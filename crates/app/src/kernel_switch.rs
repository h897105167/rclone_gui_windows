//! 换内核的那套顺序：先停、再写配置、再起，起不来就退回去。
//!
//! 这里只写顺序和判断，不碰进程、不碰磁盘——那两件事由调用方通过 [`Backend`] 提供。
//! 分开的唯一理由是能测：换内核真正的难点不是「怎么起一个进程」（`core` 里已经有了），
//! 而是「起不来的时候谁负责把用户放回一个能用的状态」。这条责任链用假后端跑一遍
//! 就能看清，不需要真的杀掉一个 rclone。
//!
//! 三条硬规矩，违反任何一条都会让用户觉得「我点了个按钮，程序就废了」：
//!
//! 1. 只停我们自己拉起来的那个进程（`core::Running::stop` 只杀自己的 pid 句柄）。
//!    用户自己开着的 rclone 不在这个句柄里，所以永远不会被这里误杀。
//! 2. 写配置之前先记下旧值。写失败、起不来，都要按旧值退回去——不能留下「配置写着 A、
//!    跑着的什么都没有」这种状态。
//! 3. 退回去之后要把旧内核**重新起起来**。旧配置是对的，就是那一轮没跑而已。

/// 换内核之前的配置快照。只还原切换会修改的设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub mode: String,
    pub path: String,
    pub kept_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// 新内核已启动并握手成功。
    Connected,
    /// 切换失败，旧连接恢复；附带失败原因（包括配置回写错误）。
    KeptOld(String),
    /// 切换失败，未恢复旧连接。
    Degraded(String),
}

#[async_trait::async_trait]
pub trait Backend: Send {
    /// 只停止已有的自家子进程，并使它的连接状态失效。
    async fn stop(&mut self);
    fn running(&mut self) -> bool;
    async fn commit(&mut self, path: &str) -> Result<(), String>;
    /// 启动候选并握手；失败时返回原因，不负责回滚。
    async fn start_candidate(&mut self) -> Result<(), String>;
    async fn restore(&mut self, before: Snapshot) -> Result<(), String>;
    /// 恢复切换前的连接；原来没连接时不得凭空启动旧内核。
    async fn recover(&mut self) -> bool;
}

pub async fn run(backend: &mut dyn Backend, before: Snapshot, want: &str) -> Verdict {
    if backend.running() {
        backend.stop().await;
    }
    let reason = match backend.commit(want).await {
        Err(e) => format!("保存内核设置失败：{e}"),
        Ok(()) => match backend.start_candidate().await {
            Ok(()) => return Verdict::Connected,
            Err(e) => {
                // TCP 就绪不等于 RC 握手成功。候选可能还在运行，必须先清理它。
                backend.stop().await;
                e
            }
        },
    };

    let reason = match backend.restore(before).await {
        Ok(()) => reason,
        Err(e) => format!("{reason}；退回旧设置也失败：{e}"),
    };
    if backend.recover().await {
        Verdict::KeptOld(reason)
    } else {
        // 恢复握手也可能失败但留下子进程或其会话，需要同样的清理。
        backend.stop().await;
        Verdict::Degraded(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        log: Vec<&'static str>,
        running: bool,
        had_owned: bool,
        had_external: bool,
        saves: bool,
        candidate_alive: bool,
        candidate_live: bool,
        rollback_live: bool,
        restore_ok: bool,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                log: Vec::new(),
                running: true,
                had_owned: true,
                had_external: false,
                saves: true,
                candidate_alive: true,
                candidate_live: true,
                rollback_live: true,
                restore_ok: true,
            }
        }
    }

    #[async_trait::async_trait]
    impl Backend for Fake {
        async fn stop(&mut self) {
            if self.running {
                self.log.push("stop owned");
                self.running = false;
            }
        }

        fn running(&mut self) -> bool {
            self.running
        }

        async fn commit(&mut self, _path: &str) -> Result<(), String> {
            self.log.push("commit");
            self.saves.then_some(()).ok_or_else(|| "disk full".into())
        }

        async fn start_candidate(&mut self) -> Result<(), String> {
            self.log.push("start candidate");
            self.running = self.candidate_alive;
            self.candidate_live
                .then_some(())
                .ok_or_else(|| "handshake failed".into())
        }

        async fn restore(&mut self, before: Snapshot) -> Result<(), String> {
            assert_eq!(before.kept_paths, vec!["old custom path".to_string()]);
            self.log.push("restore config");
            self.restore_ok
                .then_some(())
                .ok_or_else(|| "cannot save".into())
        }

        async fn recover(&mut self) -> bool {
            assert!(
                !self.running,
                "must not start rollback with candidate still running"
            );
            if self.had_owned {
                self.log.push("restart previous owned core");
                self.running = true;
                self.rollback_live
            } else if self.had_external {
                self.log.push("reconnect external");
                self.rollback_live
            } else {
                false
            }
        }
    }

    fn before(mode: &str) -> Snapshot {
        Snapshot {
            mode: mode.into(),
            path: "original".into(),
            kept_paths: vec!["old custom path".into()],
        }
    }

    #[tokio::test]
    async fn successful_switch_keeps_the_connected_candidate() {
        let mut f = Fake::default();
        assert_eq!(
            run(&mut f, before("managed"), "new").await,
            Verdict::Connected
        );
        assert_eq!(f.log, ["stop owned", "commit", "start candidate"]);
        assert!(f.running);
    }

    #[tokio::test]
    async fn live_process_with_failed_handshake_is_stopped_before_rollback() {
        let mut f = Fake {
            candidate_live: false,
            ..Fake::default()
        };
        assert!(matches!(
            run(&mut f, before("managed"), "new").await,
            Verdict::KeptOld(_)
        ));
        assert_eq!(
            f.log,
            [
                "stop owned",
                "commit",
                "start candidate",
                "stop owned",
                "restore config",
                "restart previous owned core",
            ]
        );
    }

    #[tokio::test]
    async fn rollback_failure_stops_the_unusable_previous_child() {
        let mut f = Fake {
            candidate_alive: false,
            candidate_live: false,
            rollback_live: false,
            ..Fake::default()
        };
        assert!(matches!(
            run(&mut f, before("managed"), "new").await,
            Verdict::Degraded(_)
        ));
        assert_eq!(f.log.last(), Some(&"stop owned"));
        assert!(!f.running);
    }

    #[tokio::test]
    async fn unsuccessful_save_does_not_start_candidate_and_reports_rollback_save_error() {
        let mut f = Fake {
            saves: false,
            restore_ok: false,
            ..Fake::default()
        };
        let Verdict::KeptOld(why) = run(&mut f, before("managed"), "new").await else {
            panic!("the previous connection was restored");
        };
        assert!(why.contains("disk full") && why.contains("cannot save"));
        assert_eq!(
            f.log,
            [
                "stop owned",
                "commit",
                "restore config",
                "restart previous owned core"
            ]
        );
    }

    #[tokio::test]
    async fn external_rollback_only_stops_the_owned_candidate() {
        let mut f = Fake {
            running: false,
            had_owned: false,
            had_external: true,
            candidate_live: false,
            ..Fake::default()
        };
        assert!(matches!(
            run(&mut f, before("external"), "new").await,
            Verdict::KeptOld(_)
        ));
        assert_eq!(
            f.log,
            [
                "commit",
                "start candidate",
                "stop owned",
                "restore config",
                "reconnect external"
            ]
        );
        assert!(!f.running);
    }

    #[tokio::test]
    async fn no_previous_session_means_no_rollback_start() {
        let mut f = Fake {
            running: false,
            had_owned: false,
            candidate_alive: false,
            candidate_live: false,
            ..Fake::default()
        };
        assert!(matches!(
            run(&mut f, before("managed"), "new").await,
            Verdict::Degraded(_)
        ));
        assert_eq!(f.log, ["commit", "start candidate", "restore config"]);
    }
}
