//! LAN 输入子流握手, 重置时拒绝旧代次.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind { Lan }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FunctionalChannel { Input }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteOffer {
    pub channel: FunctionalChannel,
    pub epoch: u64,
    pub transport: Option<TransportKind>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteMessage {
    Offer(RouteOffer),
    Ready { channel: FunctionalChannel, epoch: u64 },
    Commit { channel: FunctionalChannel, epoch: u64 },
    Committed { channel: FunctionalChannel, epoch: u64 },
}
impl RouteMessage {
    fn channel(self) -> FunctionalChannel {
        match self { Self::Offer(offer) => offer.channel, Self::Ready { channel, .. } | Self::Commit { channel, .. } | Self::Committed { channel, .. } => channel }
    }
    pub fn epoch(self) -> u64 {
        match self { Self::Offer(offer) => offer.epoch, Self::Ready { epoch, .. } | Self::Commit { epoch, .. } | Self::Committed { epoch, .. } => epoch }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase { Quiescing, AwaitReady, AwaitCommit, AwaitCommitted, CommittedReply }
#[derive(Clone, Copy, Debug)]
struct Pending { offer: RouteOffer, phase: Phase }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteEffect {
    /// 为 true 时, 输入接收者必须先释放按键/按钮, 发送者停止捕获, 才能调用 quiesced.
    pub quiesce: bool,
    pub outbound: Option<RouteMessage>,
}

#[derive(Debug)]
pub struct ChannelRoute {
    channel: FunctionalChannel,
    host: bool,
    highest_epoch: u64,
    pending: Option<Pending>,
    receive: Option<RouteOffer>,
    send: Option<RouteOffer>,
}

impl ChannelRoute {
    pub fn new(channel: FunctionalChannel, host: bool) -> Self {
        Self { channel, host, highest_epoch: 0, pending: None, receive: None, send: None }
    }

    fn pause(&mut self) {
        self.receive = None;
        self.send = None;
    }

    /// host 开始切换, 此时尚不发送 offer. 调用方完成状态释放后调用 quiesced.
    pub fn begin(&mut self, transport: Option<TransportKind>) -> Result<u64> {
        if !self.host { bail!("只有 host 可以提出路径方案"); }
        if self.pending.is_some() { bail!("已有路径切换正在进行"); }
        let epoch = self.highest_epoch.checked_add(1).ok_or_else(|| anyhow::anyhow!("路径代次已耗尽"))?;
        self.highest_epoch = epoch;
        self.pause();
        self.pending = Some(Pending { offer: RouteOffer { channel: self.channel, epoch, transport }, phase: Phase::Quiescing });
        tracing::info!(channel = ?self.channel, epoch, ?transport, "功能路径开始切换, 等待状态释放");
        Ok(epoch)
    }

    pub fn quiesced(&mut self, epoch: u64) -> Result<RouteMessage> {
        let Some(pending) = self.pending.as_mut() else { bail!("没有正在进行的路径切换"); };
        if pending.offer.epoch != epoch || pending.phase != Phase::Quiescing { bail!("路径状态释放确认不匹配当前切换"); }
        if self.host {
            pending.phase = Phase::AwaitReady;
            Ok(RouteMessage::Offer(pending.offer))
        } else {
            pending.phase = Phase::AwaitCommit;
            Ok(RouteMessage::Ready { channel: self.channel, epoch })
        }
    }

    pub fn receive_message(&mut self, message: RouteMessage) -> Result<RouteEffect> {
        if message.channel() != self.channel { bail!("路径消息属于其他功能"); }
        let epoch = message.epoch();
        if let RouteMessage::Offer(offer) = message {
            if self.host { bail!("client 不能向 host 提出路径方案"); }
            if epoch == 0 || epoch <= self.highest_epoch { bail!("路径方案代次过期或重复"); }
            self.highest_epoch = epoch;
            self.pause();
            self.pending = Some(Pending { offer, phase: Phase::Quiescing });
            return Ok(RouteEffect { quiesce: true, outbound: None });
        }
        let Some(pending) = self.pending else { bail!("没有匹配的路径切换"); };
        if epoch != pending.offer.epoch { bail!("路径确认代次不匹配"); }
        let outbound = match (self.host, pending.phase, message) {
            (true, Phase::AwaitReady, RouteMessage::Ready { .. }) => {
                // 在 commit 发出前接收端已准备好, 避免另一条更快链路的数据超越 Committed.
                self.receive = Some(pending.offer);
                self.pending.as_mut().expect("已核对 pending").phase = Phase::AwaitCommitted;
                Some(RouteMessage::Commit { channel: self.channel, epoch })
            }
            (false, Phase::AwaitCommit, RouteMessage::Commit { .. }) => {
                self.receive = Some(pending.offer);
                self.pending.as_mut().expect("已核对 pending").phase = Phase::CommittedReply;
                Some(RouteMessage::Committed { channel: self.channel, epoch })
            }
            (true, Phase::AwaitCommitted, RouteMessage::Committed { .. }) => {
                self.send = Some(pending.offer);
                self.pending = None;
                tracing::info!(channel = ?self.channel, epoch, transport = ?pending.offer.transport, "功能路径提交已确认");
                None
            }
            _ => bail!("路径消息与当前协商阶段不符"),
        };
        Ok(RouteEffect { quiesce: false, outbound })
    }

    /// client 必须先发送并 flush Committed, 之后才开启新路径发送.
    pub fn reply_sent(&mut self, message: RouteMessage) -> Result<()> {
        let Some(pending) = self.pending else { bail!("没有匹配的路径切换"); };
        if self.host || pending.phase != Phase::CommittedReply || message != (RouteMessage::Committed { channel: self.channel, epoch: pending.offer.epoch }) {
            bail!("路径提交发送确认不匹配");
        }
        self.send = Some(pending.offer);
        self.pending = None;
        tracing::info!(channel = ?self.channel, epoch = pending.offer.epoch, transport = ?pending.offer.transport, "功能路径提交确认已发送");
        Ok(())
    }


    pub fn latest_epoch(&self) -> u64 { self.highest_epoch }
    pub fn sending_route(&self) -> Option<RouteOffer> { self.send }
    pub fn receiving_route(&self) -> Option<RouteOffer> { self.receive }
    pub fn is_switching(&self) -> bool { self.pending.is_some() }

    /// 中断时不恢复已释放的旧输入状态, 重新协商并由用户重新激活.
    pub fn cancel(&mut self) { self.pause(); self.pending = None; }
}
