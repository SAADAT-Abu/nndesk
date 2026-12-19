// 宿主光标发布器容量回收、同步等待与注册表恢复钩子。
// @author kongweiguang

impl CursorPublisher {
    /// 同步预留一个出队槽位；失败时调用方不得消费邮箱或提交 prepared receipt。
    pub(crate) fn try_reserve(&self) -> Option<mpsc::Permit<'_, ControlMessage>> {
        self.tx.try_reserve().ok()
    }

    /// 记录发布器回收槽位：驱动独立于已取消旧屏泵的注册表排空，
    /// 并以条件变量唤醒等待确认切屏目标帧预留的阻塞视频线程。
    pub(crate) fn notify_capacity(&self) {
        // 先完成注册表冲刷再递增条件变量代次，等待者读到新代次时队列已实际推进，
        // 不会出现“看到已通知但旧屏边界尚未冲刷”的丢失唤醒。
        let recovery = self
            .recovery_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(state) = recovery.and_then(|weak| weak.upgrade()) {
            HostCursorRegistry::flush_capacity_recovery(&state);
        }
        self.capacity_changed.notify_waiters();
        {
            let (generation, wakeup) = &*self.capacity_generation;
            let mut generation = generation.lock().unwrap_or_else(|p| p.into_inner());
            *generation = generation.wrapping_add(1);
            wakeup.notify_all();
        }
    }

    /// 绑定所属注册表，使发布器回收容量时自动冲刷旧主屏的耐久待发表。
    pub(crate) fn attach_recovery(&self, state: Weak<Mutex<CursorRegistryState>>) {
        *self
            .recovery_state
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(state);
    }

    /// 读取容量回收代次；调用方必须在尝试排空旧屏队列前捕获，作为条件变量基线。
    pub(crate) fn capacity_epoch(&self) -> u64 {
        let (generation, _) = &*self.capacity_generation;
        *generation.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 确认切屏目标帧在同步视频线程内等待基线之后的一次队列回收；用条件变量而非忙轮询，
    /// 超时后返回 false 让上层背压/丢帧，发布器恢复仍会继续排出旧屏边界。
    pub(crate) fn wait_for_capacity_blocking(&self, timeout: Duration, observed: u64) -> bool {
        let deadline = Instant::now() + timeout;
        let (generation, wakeup) = &*self.capacity_generation;
        let mut generation = generation.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if *generation != observed {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, waited) = wakeup
                .wait_timeout_while(generation, remaining, |current| *current == observed)
                .unwrap_or_else(|p| p.into_inner());
            generation = next;
            if *generation != observed {
                return true;
            }
            if waited.timed_out() {
                return false;
            }
        }
    }
}
