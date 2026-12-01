//! 外部参数只在 API 入口转换一次；内部使用校验后的值。

use std::net::{IpAddr, Ipv4Addr};

use crate::{fail, ChatModelInput, CoreError, CoreResult, ErrorCode, PageRequest};

pub(super) struct Name(pub String);

impl TryFrom<String> for Name {
    type Error = CoreError;
    fn try_from(value: String) -> CoreResult<Self> {
        let value = value.trim();
        if value.is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "名称为空"));
        }
        Ok(Self(value.to_string()))
    }
}

impl Name {
    pub fn document(value: String) -> CoreResult<Self> {
        let name = Self::try_from(value)?;
        if name.0.chars().count() > 200 {
            return Err(fail(ErrorCode::InvalidArgument, "名称超过 200 个字符"));
        }
        Ok(name)
    }
}

pub(super) struct Limit<const MAX: usize>(pub usize);

impl<const MAX: usize> TryFrom<i32> for Limit<MAX> {
    type Error = CoreError;
    fn try_from(value: i32) -> CoreResult<Self> {
        if value < 1 || value as usize > MAX {
            return Err(fail(
                ErrorCode::InvalidArgument,
                format!("limit 取 1～{MAX}"),
            ));
        }
        Ok(Self(value as usize))
    }
}

pub(super) struct Cursor(pub usize);

impl TryFrom<String> for Cursor {
    type Error = CoreError;
    fn try_from(value: String) -> CoreResult<Self> {
        value
            .parse()
            .map(Self)
            .map_err(|_| fail(ErrorCode::InvalidArgument, "cursor"))
    }
}

pub(super) struct ValidPage {
    pub start: Cursor,
    pub limit: Limit<200>,
}

impl TryFrom<PageRequest> for ValidPage {
    type Error = CoreError;
    fn try_from(value: PageRequest) -> CoreResult<Self> {
        Ok(Self {
            start: match value.cursor {
                Some(cursor) => Cursor::try_from(cursor)?,
                None => Cursor(0),
            },
            limit: Limit::try_from(value.limit)?,
        })
    }
}

pub(super) struct BaseUrl(pub String);

impl TryFrom<String> for BaseUrl {
    type Error = CoreError;
    fn try_from(value: String) -> CoreResult<Self> {
        let invalid = || {
            fail(
                ErrorCode::InvalidArgument,
                "请求地址必须是有效 HTTPS URL（本机和私网允许 HTTP）",
            )
        };
        if value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
        {
            return Err(invalid());
        }
        let (scheme, rest) = value.split_once("://").ok_or_else(invalid)?;
        if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
            return Err(invalid());
        }
        let authority = rest
            .split(['/', '?', '#'])
            .next()
            .expect("split 总有第一段");
        let host_port = authority.rsplit('@').next().expect("split 总有第一段");
        let (host, port) = if let Some(ipv6) = host_port.strip_prefix('[') {
            let (host, suffix) = ipv6.split_once(']').ok_or_else(invalid)?;
            host.parse::<std::net::Ipv6Addr>().map_err(|_| invalid())?;
            let port = if suffix.is_empty() {
                None
            } else {
                Some(suffix.strip_prefix(':').ok_or_else(invalid)?)
            };
            (host, port)
        } else {
            let (host, port) = match host_port.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (host_port, None),
            };
            if host.is_empty()
                || !host.split('.').all(|label| {
                    !label.is_empty()
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label.chars().all(|c| c.is_alphanumeric() || c == '-')
                })
            {
                return Err(invalid());
            }
            (host, port)
        };
        if let Some(port) = port {
            if port.is_empty()
                || !port.bytes().all(|c| c.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return Err(invalid());
            }
        }
        let local = host.eq_ignore_ascii_case("localhost")
            || match host.parse::<IpAddr>() {
                Ok(IpAddr::V4(ip)) => ip == Ipv4Addr::LOCALHOST || ip.is_private(),
                Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local(),
                Err(_) => false,
            };
        if scheme.eq_ignore_ascii_case("http") && !local {
            return Err(invalid());
        }
        Ok(Self(value))
    }
}

pub(super) struct ModelInput {
    pub name: Name,
    pub context_window: Option<i32>,
    pub max_output: Option<i32>,
}

impl TryFrom<ChatModelInput> for ModelInput {
    type Error = CoreError;
    fn try_from(input: ChatModelInput) -> CoreResult<Self> {
        let name = Name::try_from(input.name)?;
        if input
            .context_window
            .into_iter()
            .chain(input.max_output)
            .any(|count| count <= 0)
        {
            return Err(fail(
                ErrorCode::InvalidArgument,
                "模型上下文和输出长度必须是正数",
            ));
        }
        Ok(Self {
            name,
            context_window: input.context_window,
            max_output: input.max_output,
        })
    }
}

pub(super) struct Speed(pub f32);

impl TryFrom<f32> for Speed {
    type Error = CoreError;
    fn try_from(value: f32) -> CoreResult<Self> {
        let invalid = || {
            fail(
                ErrorCode::InvalidArgument,
                "speed 必须是可用于定时器的有限正数",
            )
        };
        if !value.is_finite() || value <= 0.0 {
            return Err(invalid());
        }
        // Fake 最长的模拟延迟是两秒的模型加载；拒绝无法表示的定时器。
        let longest = std::time::Duration::try_from_secs_f32(2.0 / value).map_err(|_| invalid())?;
        if std::time::Instant::now().checked_add(longest).is_none() {
            return Err(invalid());
        }
        Ok(Self(value))
    }
}
