//! 可替换指针移动事件的按窗口绑定合并队列。
//! 设计原因：指针移动只需最新位置，按键/点击/释放屏障不可丢弃或合并；把移动从有界可靠输入通道分离，
//! 避免高频拖动塞满 256 槽后误取消整条单应用会话。@author kongweiguang

use crate::ControlMessage as Message;
use nndesk_protocol::AppWindowInputEvent;
use std::collections::BTreeMap;

type BindingKey = (u64, u16, u64, u64);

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
            } => (*window_id, *stream_slot, *generation, 0),
            Message::AppWindowInputEpoch {
                window_id,
                stream_slot,
                generation,
                input_epoch,
                event: AppWindowInputEvent::Pointer { .. },
            } => (*window_id, *stream_slot, *generation, *input_epoch),
            _ => return Some(message),
        };
        self.pending.insert(key, message);
        None
    }

    /// 按绑定键稳定取出全部待投递移动，保持测试可重复性。
    pub fn take(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.pending).into_values().collect()
    }

    /// 仅移除指定绑定的待发移动，兄弟窗口的排队指针保持不动。
    pub fn remove_binding(&mut self, window_id: u64, stream_slot: u16, generation: u64) -> usize {
        let before = self.pending.len();
        self.pending
            .retain(|key, _| (key.0, key.1, key.2) != (window_id, stream_slot, generation));
        before - self.pending.len()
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

/// 判断输入消息是否精确属于指定视频绑定，供绑定级队列失效保留兄弟窗口事件。
pub fn input_matches_binding(
    message: &Message,
    window_id: u64,
    stream_slot: u16,
    generation: u64,
) -> bool {
    match message {
        Message::AppWindowInput {
            window_id: id,
            stream_slot: slot,
            generation: generation_id,
            ..
        }
        | Message::AppWindowInputEpoch {
            window_id: id,
            stream_slot: slot,
            generation: generation_id,
            ..
        } => *id == window_id && *slot == stream_slot && *generation_id == generation,
        _ => false,
    }
}

/// 判断单条消息是否属于可被后续移动取代的输入，供调用方跳过普通队列背压。
pub fn is_coalescible_pointer(message: &Message) -> bool {
    matches!(
        message,
        Message::AppWindowInput {
            event: AppWindowInputEvent::Pointer { .. },
            ..
        } | Message::AppWindowInputEpoch {
            event: AppWindowInputEvent::Pointer { .. },
            ..
        }
    )
}
