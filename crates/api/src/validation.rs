//! 外部参数只在 API 入口转换一次；内部使用校验后的值。

use mk_ports::status;

use std::net::Ipv4Addr;
use url::{Host, Url};

#[cfg(feature = "fake")]
use crate::PageRequest;
use crate::{fail, ChatTarget, CoreError, CoreResult, ModelRef};

pub(super) struct Name(pub String);

impl TryFrom<String> for Name {
    type Error = CoreError;
    fn try_from(value: String) -> CoreResult<Self> {
        let value = value.trim();
        if value.is_empty() {
            return Err(fail(status::INVALID_ARGUMENT));
        }
        Ok(Self(value.to_string()))
    }
}

impl Name {
    pub fn document(value: String) -> CoreResult<Self> {
        let name = Self::try_from(value)?;
        if name.0.chars().count() > 200 {
            return Err(fail(status::INVALID_ARGUMENT));
        }
        Ok(name)
    }
}

pub(super) struct Limit<const MAX: usize>(pub usize);

impl<const MAX: usize> TryFrom<i32> for Limit<MAX> {
    type Error = CoreError;
    fn try_from(value: i32) -> CoreResult<Self> {
        if value < 1 || value as usize > MAX {
            return Err(fail(status::INVALID_ARGUMENT));
        }
        Ok(Self(value as usize))
    }
}

#[cfg(feature = "fake")]
pub(super) struct Cursor(pub usize);

#[cfg(feature = "fake")]
impl TryFrom<String> for Cursor {
    type Error = CoreError;
    fn try_from(value: String) -> CoreResult<Self> {
        value
            .parse()
            .map(Self)
            .map_err(|_| fail(status::INVALID_ARGUMENT))
    }
}

#[cfg(feature = "fake")]
pub(super) struct ValidPage {
    pub start: Cursor,
    pub limit: Limit<200>,
}

#[cfg(feature = "fake")]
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

pub(crate) fn valid_base_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest
        .split('/')
        .next()
        .expect("split always yields the first item");
    if authority.is_empty()
        || authority.contains('@')
        || value.contains('\\')
        || value.contains(char::is_whitespace)
        || value.contains(char::is_control)
        || value.contains(['?', '#'])
    {
        return false;
    }
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case(url.scheme()) {
        return false;
    }
    match (url.scheme(), url.host()) {
        ("https", Some(_)) | ("http", Some(Host::Domain("localhost"))) => true,
        ("http", Some(Host::Ipv4(ip))) => ip == Ipv4Addr::LOCALHOST || ip.is_private(),
        ("http", Some(Host::Ipv6(ip))) => ip.is_unique_local(),
        _ => false,
    }
}

pub(super) fn model_ref(model: &ModelRef) -> CoreResult<()> {
    if model.provider_id.trim().is_empty() || model.model_id.trim().is_empty() {
        return Err(fail(status::INVALID_ARGUMENT));
    }
    Ok(())
}

pub(super) fn budget(context_window: i32, max_output: i32) -> CoreResult<()> {
    if context_window <= 0 || max_output <= 0 {
        return Err(fail(status::INVALID_ARGUMENT));
    }
    Ok(())
}

pub(super) fn target(target: &ChatTarget, key: &str) -> CoreResult<()> {
    if !valid_base_url(&target.base_url) || target.model_name.trim().is_empty() {
        return Err(fail(status::INVALID_ARGUMENT));
    }
    if key.trim().is_empty() {
        return Err(fail(status::API_KEY_MISSING));
    }
    if key.contains(char::is_control) {
        return Err(fail(status::INVALID_ARGUMENT));
    }
    Ok(())
}

#[cfg(feature = "fake")]
pub(super) struct Speed(pub f32);

#[cfg(feature = "fake")]
impl TryFrom<f32> for Speed {
    type Error = CoreError;
    fn try_from(value: f32) -> CoreResult<Self> {
        let invalid = || fail(status::INVALID_ARGUMENT);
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
