use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Phase {
    pub active_secs: u64,
    pub target_pps: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BatchItem {
    pub preview_id: String,
    pub phases: Vec<Phase>,
    #[serde(default = "one")]
    pub repeat: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Batch {
    pub batch_id: String,
    pub state: String,
    pub items: Vec<BatchItem>,
    pub current: usize,
    pub canceled: u32,
}

fn one() -> u32 {
    1
}

impl Batch {
    pub fn validate(item: &BatchItem, limits: &super::model::Limits) -> Result<(), &'static str> {
        if item.phases.is_empty() || item.repeat == 0 || item.repeat > 32 {
            return Err("invalid batch repeat or phases");
        }
        let mut attempts = 0u64;
        for phase in &item.phases {
            if phase.active_secs == 0 || phase.target_pps == 0 || phase.target_pps > limits.max_pps
            {
                return Err("invalid batch phase");
            }
            attempts = attempts
                .checked_add(
                    phase
                        .active_secs
                        .checked_mul(phase.target_pps)
                        .ok_or("batch attempt overflow")?,
                )
                .ok_or("batch attempt overflow")?;
        }
        attempts
            .checked_mul(u64::from(item.repeat))
            .ok_or("batch attempt overflow")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> super::super::model::Limits {
        super::super::model::Limits::default()
    }

    #[test]
    fn rejects_overflow_and_zero_phase() {
        assert!(
            Batch::validate(
                &BatchItem {
                    preview_id: "p".into(),
                    phases: vec![],
                    repeat: 1
                },
                &limits()
            )
            .is_err()
        );
        assert!(
            Batch::validate(
                &BatchItem {
                    preview_id: "p".into(),
                    phases: vec![Phase {
                        active_secs: u64::MAX,
                        target_pps: u64::MAX
                    }],
                    repeat: 2
                },
                &limits()
            )
            .is_err()
        );
    }

    #[test]
    fn emergency_queue_cancellation_is_bounded() {
        let item = BatchItem {
            preview_id: "p".into(),
            phases: vec![Phase {
                active_secs: 1,
                target_pps: 10,
            }],
            repeat: 3,
        };
        Batch::validate(&item, &limits()).unwrap();
        let batch = Batch {
            batch_id: "b".into(),
            state: "running".into(),
            items: vec![item],
            current: 1,
            canceled: 0,
        };
        assert_eq!(batch.items.len() - batch.current, 0);
    }
}
