use std::sync::Arc;

use crate::caps::{Constraint, Domain};
use crate::chunk::{Chunk, TensorChunk, TensorData};
use crate::cuda::CudaDevice;
use crate::element::{Adapter, Transform};
use crate::elements::device_transfer::{demands_domain, domain_transfer};
use crate::error::Result;
use crate::window::WindowReq;

pub struct CudaUpload {
    pub device: Arc<CudaDevice>,
}

impl CudaUpload {
    pub fn adapter(device: Arc<CudaDevice>) -> Adapter {
        Adapter {
            template: domain_transfer(Domain::System, Domain::Cuda),
            build: Box::new(move |target| {
                demands_domain(target, Domain::Cuda).then(|| {
                    Box::new(CudaUpload {
                        device: device.clone(),
                    }) as Box<dyn Transform>
                })
            }),
        }
    }
}

impl Transform for CudaUpload {
    fn identity(&self) -> String {
        "CudaUpload".into()
    }

    fn constraint(&self) -> Constraint {
        domain_transfer(Domain::System, Domain::Cuda)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.tensor()?.crop_to(&out.bbox)?;
        let values = self.device.upload(input.system())?;
        Ok(Chunk::Tensor(TensorChunk {
            data: TensorData::Cuda {
                values: Arc::new(values),
                device: self.device.clone(),
            },
            ..input
        }))
    }
}

pub struct CudaDownload;

impl CudaDownload {
    pub fn adapter() -> Adapter {
        Adapter {
            template: domain_transfer(Domain::Cuda, Domain::System),
            build: Box::new(|target| {
                demands_domain(target, Domain::System)
                    .then(|| Box::new(CudaDownload) as Box<dyn Transform>)
            }),
        }
    }
}

impl Transform for CudaDownload {
    fn identity(&self) -> String {
        "CudaDownload".into()
    }

    fn constraint(&self) -> Constraint {
        domain_transfer(Domain::Cuda, Domain::System)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.tensor()?.crop_to(&out.bbox)?;
        let (values, device) = input.cuda();
        let values = device.download(values)?;
        Ok(Chunk::Tensor(TensorChunk {
            data: TensorData::System(values),
            ..input
        }))
    }
}
