use crate::caps::{
    CapsPattern, CapsSet, Constraint, Domain, FieldMask, SetField, TensorDtype, TensorPattern,
};
use crate::chunk::{Chunk, TensorChunk, TensorData};
use crate::element::Fanin;
use crate::error::{Error, Result};
use crate::window::{TimeInterval, WindowReq};

pub struct TimeStack {
    pub steps: usize,
    pub channels: usize,
}

impl TimeStack {
    fn step_interval(&self, time: TimeInterval, step: usize) -> TimeInterval {
        let span = i128::from(time.end_ms) - i128::from(time.start_ms);
        let boundary = |k: usize| time.start_ms + (span * k as i128 / self.steps as i128) as i64;
        TimeInterval::new(boundary(step), boundary(step + 1))
    }
}

fn system_tensor(channels: usize) -> CapsPattern {
    CapsPattern::Tensor(TensorPattern {
        dtype: SetField::one(TensorDtype::F32),
        channels: SetField::one(channels as u16),
        domain: SetField::one(Domain::System),
        ..TensorPattern::default()
    })
}

impl Fanin for TimeStack {
    fn identity(&self) -> String {
        format!("TimeStack steps={} channels={}", self.steps, self.channels)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(system_tensor(self.channels)),
            passthrough: FieldMask {
                crs: true,
                resolution: true,
                chunk_px: true,
                ..FieldMask::default()
            },
            output: system_tensor(self.steps * self.channels),
        }
    }

    fn time_varying(&self) -> bool {
        true
    }

    fn plans_own_time(&self) -> bool {
        true
    }

    fn plan(&self, out: &WindowReq, k: usize) -> WindowReq {
        out.with_time(out.time.map(|time| self.step_interval(time, k)))
    }

    fn compute(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk> {
        if out.time.is_none() {
            return Err(Error::Source(
                "a time stack splits the pull time into steps, and the request has none".into(),
            ));
        }
        let steps = inputs
            .iter()
            .map(|input| input.tensor()?.crop_to(&out.bbox))
            .collect::<Result<Vec<_>>>()?;
        let data = steps
            .iter()
            .flat_map(|step| step.system().iter().copied())
            .collect();
        Ok(Chunk::Tensor(TensorChunk {
            data: TensorData::System(data),
            channels: (self.steps * self.channels) as u16,
            bbox: out.bbox,
            resolution: out.resolution,
            crs: steps[0].crs.clone(),
        }))
    }
}
