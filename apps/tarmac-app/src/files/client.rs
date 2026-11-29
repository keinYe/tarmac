//! Project file requests (docs/app-rust-spec.md section 14) sent through the local daemon bridge
//! or a remote host worker, and matched to their results by ticket.

use serde_json::Value;
use tarmac_proto::ClientError;

/// A failed file request: the daemon's error code (section 14.5) or a connection problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileError {
    pub code: String,
    pub message: String,
}

impl FileError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        FileError {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn disconnected() -> Self {
        FileError::new("disconnected", "与 daemon 的连接已断开")
    }

    pub fn timeout() -> Self {
        FileError::new("timeout", "请求超时")
    }

    /// The message shown to the user.
    pub fn describe(&self) -> String {
        let text = match self.code.as_str() {
            "not-project" => "这个目录不是会话所在的项目目录",
            "bad-path" => "路径无效",
            "outside-root" => "路径超出了项目目录",
            "read-only" => "主目录或根目录下的项目只能浏览，不能修改",
            "not-found" => "文件或目录不存在",
            "not-dir" => "不是目录",
            "exists" => "已存在同名的文件或目录",
            "changed" => "文件在磁盘上已被修改",
            "too-large" => "文件超过 50 MB，不能打开",
            "trash-unavailable" => "这个项目所在位置没有回收站",
            "limit" => "超出了请求的限制",
            "disconnected" => "与 daemon 的连接已断开",
            "timeout" => "请求超时",
            tarmac_proto::FOREGROUND_REJECTED => "会话的前台程序刚刚变化，请重试",
            tarmac_proto::STALE_SESSION => "会话已经结束",
            tarmac_proto::INVALID_REMOTE_REQUEST => "内容无效",
            _ => return format!("操作失败：{}", self.message),
        };
        text.to_owned()
    }
}

impl From<ClientError> for FileError {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Rejected { code, message } => FileError::new(code, message),
            ClientError::Daemon(code) => FileError::new(code.clone(), code),
            ClientError::Timeout | ClientError::TimeoutBeforeSend => FileError::timeout(),
            ClientError::Disconnected => FileError::disconnected(),
            other => FileError::new("io", other.to_string()),
        }
    }
}

pub type FileResult = Result<Value, FileError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_rejections_keep_code_and_message() {
        let error = FileError::from(ClientError::Rejected {
            code: "changed".to_owned(),
            message: "the file changed on disk since it was read".to_owned(),
        });
        assert_eq!(error.code, "changed");
        assert_eq!(error.describe(), "文件在磁盘上已被修改");
        assert_eq!(
            FileError::from(ClientError::Disconnected),
            FileError::disconnected()
        );
        let other = FileError::new("weird", "boom");
        assert_eq!(other.describe(), "操作失败：boom");
    }
}
