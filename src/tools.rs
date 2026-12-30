pub(crate) mod multimodal;
mod office_write;
mod patch;
mod search;
mod semantic;
mod symbol_index;
#[cfg(unix)]
mod shell_pool;
use crate::platform::{self, Dir};
use crate::sandbox::SandboxPolicy;
use futures_util::StreamExt;
use reqwest::{Client, Url, redirect::Policy};
use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

#[cfg(unix)]
use {
    crate::platform::{dir_flags, file_flags, is_link_or_gone},
    rustix::{
        fs::{Mode, openat},
        io::Errno,
    },
    std::os::unix::fs::MetadataExt,
};

mod types;
pub(crate) use types::*;
mod ops;
mod files;
pub(crate) use files::*;
mod fetch;
pub(crate) use fetch::*;





























































































#[cfg(all(test, unix))]
mod tests;





