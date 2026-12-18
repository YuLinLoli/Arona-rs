use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc};

const MAX_MESSAGES: usize = 64;
const MAX_BYTES: usize = 32 * 1024 * 1024;
static BUDGET: Semaphore = Semaphore::const_new(MAX_BYTES);
static MESSAGES: AtomicUsize = AtomicUsize::new(0);

pub(super) struct Reservation {
    _permit: SemaphorePermit<'static>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        MESSAGES.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn usage() -> (usize, usize) {
    (
        MESSAGES.load(Ordering::Relaxed),
        MAX_BYTES - BUDGET.available_permits(),
    )
}

type Frame<Message> = (Message, Reservation);

#[derive(Clone)]
pub(super) struct Queue<Message>(mpsc::Sender<Frame<Message>>);

impl<Message> Queue<Message> {
    pub(super) fn new() -> (Self, mpsc::Receiver<Frame<Message>>) {
        let (sender, receiver) = mpsc::channel(MAX_MESSAGES);
        (Self(sender), receiver)
    }

    pub(super) fn enqueue(
        &self,
        bytes: usize,
        build: impl FnOnce() -> Message,
    ) -> Result<(), String> {
        let slot = self
            .0
            .try_reserve()
            .map_err(|err| format!("WebSocket 发送队列不可用：{err}"))?;
        let size = u32::try_from(bytes).map_err(|_| "WebSocket 消息过大")?;
        let permit = BUDGET
            .try_acquire_many(size)
            .map_err(|_| format!("WebSocket 待发送数据超过 32 MiB，拒绝本帧（{bytes} 字节）"))?;
        let message = build();
        MESSAGES.fetch_add(1, Ordering::Relaxed);
        slot.send((message, Reservation { _permit: permit }));
        Ok(())
    }

    pub(super) fn same_client(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_rejects_overflow_before_copying_and_reclaims_slots() {
        let (queue, mut reader) = Queue::new();
        assert!(
            queue
                .enqueue(MAX_BYTES + 1, || panic!("不应构造超额消息"))
                .is_err()
        );
        for _ in 0..MAX_MESSAGES {
            queue.enqueue(1, || ()).unwrap();
        }
        assert!(queue.enqueue(1, || ()).is_err());
        drop(reader.try_recv().unwrap());
        queue.enqueue(1, || ()).unwrap();
        drop(reader);
        assert!(queue.enqueue(1, || ()).is_err());
    }
}
