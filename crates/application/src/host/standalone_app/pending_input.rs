//! 可替换指针移动事件的按窗口绑定合并队列。
//! 设计原因：指针移动只需最新位置，按键/点击/释放屏障不可丢弃或合并；把移动从有界可靠输入通道分离，
//! 避免高频拖动塞满 256 槽后误取消整条单应用会话。@author kongweiguang

use crate::ControlMessage as Message;
use nndesk_protocol::AppWindowInputEvent;
use std::collections::BTreeMap;

type BindingKey = (u64, u16, u64);

/// 仅保留每个当前视频绑定最新一条指针移动，旧位置可被后续绝对坐标安全取代。
#[derive(Default, Debug)]
pub struct PointerCoalescer {
    pending: BTreeMap<BindingKey, Message>,
}

impl PointerCoalescer {
    /// 若消息是可合并的指针移动则按绑定替换并返回 `None`；其他输入原样返回交由有序可靠通道。
    pub fn push(&mut self, message: Message) -> Option<Message> {
        let key = match &message {
            Message::AppWindowInput {
                window_id,
                stream_slot,
                generation,
                event: AppWindowInputEvent::Pointer { .. },
            } => (*window_id, *stream_slot, *generation),
            _ => return Some(message),
        };
        self.pending.insert(key, message);
        None
    }

    /// 按绑定键稳定取出全部待投递移动，保持测试可重复性。
    pub fn take(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.pending).into_values().collect()
    }

    /// 待合并移动数量，供诊断与回归断言确认没有无界堆积。
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// 当前是否没有待投递移动。
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// 判断单条消息是否属于可被后续移动取代的输入，供调用方跳过普通队列背压。
pub fn is_coalescible_pointer(message: &Message) -> bool {
    matches!(
        message,
        Message::AppWindowInput {
            event: AppWindowInputEvent::Pointer { .. },
            ..
        }
    )
}
