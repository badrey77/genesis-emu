use thiserror::Error;

#[derive(Debug, Error)]
pub enum GenesisError {
    #[error("Bus error: {0}")]
    Bus(String),
    #[error("ROM error: {0}")]
    Rom(String),
    #[error("CPU error: {0}")]
    Cpu(String),
}

pub type Result<T> = std::result::Result<T, GenesisError>;
