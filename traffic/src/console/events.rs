use std::collections::VecDeque;

use serde_json::Value;

use crate::web::SseEvent;

#[derive(Default)]
pub struct Events {
    sequence: u64,
    bytes: usize,
    records: VecDeque<SseEvent>,
}

impl Events {
    pub fn publish(&mut self, kind: &'static str, value: Value) {
        self.sequence += 1;
        let data = value.to_string();
        self.bytes += data.len();
        self.records.push_back(SseEvent {
            event: kind,
            id: Some(self.sequence),
            data,
        });
        while self.records.len() > 128 || self.bytes > 1024 * 1024 {
            self.bytes -= self
                .records
                .pop_front()
                .expect("nonempty buffer")
                .data
                .len();
        }
    }

    pub fn after(&self, sequence: Option<u64>, snapshot: impl FnOnce() -> Value) -> Vec<SseEvent> {
        let oldest = self
            .records
            .front()
            .and_then(|event| event.id)
            .unwrap_or(self.sequence);
        if let Some(sequence) =
            sequence.filter(|id| *id <= self.sequence && id.saturating_add(1) >= oldest)
        {
            return self
                .records
                .iter()
                .filter(|event| event.id > Some(sequence))
                .map(|event| SseEvent {
                    event: event.event,
                    id: event.id,
                    data: event.data.clone(),
                })
                .collect();
        }
        vec![SseEvent {
            event: "snapshot",
            id: Some(self.sequence),
            data: snapshot().to_string(),
        }]
    }
}
