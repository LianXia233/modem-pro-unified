//! 信号：TERM / INT / HUP（退出）与 USR1（netifd 的 renew）。
//!
//! netifd 收尾先发 TERM，超时才 SIGKILL；捕获 TERM 是为了在 SIGKILL 之前把
//! udhcpc/odhcp6c 收干净，不留孤儿。
//!
//! **USR1 必须自己处理**：netifd 的 `proto_dhcp_renew()` 会给「协议命令」
//! （被 exec 顶替后的 modemd wan-client）发 SIGUSR1。没有处理器时默认动作是
//! **终止进程** —— 一次 `ubus call network.interface.X renew` 就会把整条接口打死。

/// 收到的是哪种信号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// 退出（TERM / INT / HUP）。
    Terminate,
    /// 续租（USR1）：转给 udhcpc，进程继续跑。
    Renew,
}

pub struct Signals {
    #[cfg(unix)]
    inner: Option<UnixSignals>,
}

impl Signals {
    pub fn new() -> Self {
        Self {
            #[cfg(unix)]
            inner: UnixSignals::new(),
        }
    }

    /// 阻塞到收到任一信号。注册失败时永不返回（不出错、也不误触发清理）。
    pub async fn recv(&mut self) -> Event {
        #[cfg(unix)]
        {
            if let Some(s) = self.inner.as_mut() {
                return s.recv().await;
            }
            std::future::pending::<Event>().await
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            Event::Terminate
        }
    }
}

#[cfg(unix)]
struct UnixSignals {
    term: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
    hup: tokio::signal::unix::Signal,
    usr1: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl UnixSignals {
    fn new() -> Option<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Some(Self {
            term: signal(SignalKind::terminate()).ok()?,
            int: signal(SignalKind::interrupt()).ok()?,
            hup: signal(SignalKind::hangup()).ok()?,
            usr1: signal(SignalKind::user_defined1()).ok()?,
        })
    }

    async fn recv(&mut self) -> Event {
        tokio::select! {
            _ = self.term.recv() => Event::Terminate,
            _ = self.int.recv() => Event::Terminate,
            _ = self.hup.recv() => Event::Terminate,
            _ = self.usr1.recv() => Event::Renew,
        }
    }
}
