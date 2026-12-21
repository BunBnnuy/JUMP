use thiserror::Error;

#[derive(Debug, Error)]
pub enum JumError {
    #[error("{0}")]
    Message(String),
    #[error("{context}: {source}")]
    Win32 {
        context: String,
        #[source]
        source: windows::core::Error,
    },
    #[error("invalid argument: {0}")]
    InvalidArg(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, JumError>;

impl JumError {
    pub fn msg(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidArg(message.into())
    }
}

pub trait Win32Ext<T> {
    fn ctx(self, context: impl Into<String>) -> Result<T>;
}

impl<T> Win32Ext<T> for windows::core::Result<T> {
    fn ctx(self, context: impl Into<String>) -> Result<T> {
        self.map_err(|e| JumError::Win32 {
            context: context.into(),
            source: e,
        })
    }
}

pub fn last_win32_error(context: impl Into<String>) -> JumError {
    JumError::Win32 {
        context: context.into(),
        source: windows::core::Error::from_thread(),
    }
}

pub fn check_bool(ok: windows::core::BOOL, context: &str) -> Result<()> {
    if ok.as_bool() {
        Ok(())
    } else {
        Err(last_win32_error(context))
    }
}
