//! 启动就绪后核对本地代理端口是否仍由本应用拉起的内核监听。
//!
//! 启动前试绑与 SOCKS5 握手之间存在窗口：其他代理软件可能在这期间占住同一端口，
//! 握手仍可能成功，界面会显示已连接但流量走了别人。Windows 上用 TCP 监听表核对 PID。

use anyhow::{anyhow, Result};

const IPV4_ROW_LEN: usize = 24;
const IPV6_ROW_LEN: usize = 56;
const TABLE_HEADER_LEN: usize = 4;
const LOOPBACK_V4: u32 = 0x0100_007f;
#[cfg(windows)]
const QUERY_ATTEMPTS: u32 = 5;
#[cfg(windows)]
const QUERY_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortOwner {
    pub pid: u32,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListenEntry {
    pub port: u16,
    pub pid: u32,
    pub loopback_or_wildcard: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortGuardError {
    Truncated,
    BadCount,
}

pub fn decode_tcp_port(dw_local_port: u32) -> u16 {
    u16::from_be(dw_local_port as u16)
}

pub fn ipv4_loopback_or_wildcard(addr: u32) -> bool {
    addr == 0 || addr == LOOPBACK_V4
}

pub fn ipv6_loopback_or_wildcard(addr: &[u8; 16]) -> bool {
    addr.iter().all(|b| *b == 0) || *addr == ipv6_loopback()
}

fn ipv6_loopback() -> [u8; 16] {
    let mut addr = [0u8; 16];
    addr[15] = 1;
    addr
}

pub fn parse_ipv4_owner_table(buf: &[u8]) -> Result<Vec<ListenEntry>, PortGuardError> {
    parse_owner_table(buf, IPV4_ROW_LEN, |row| {
        let addr = read_u32(row, 4);
        ListenEntry {
            port: decode_tcp_port(read_u32(row, 8)),
            pid: read_u32(row, 20),
            loopback_or_wildcard: ipv4_loopback_or_wildcard(addr),
        }
    })
}

pub fn parse_ipv6_owner_table(buf: &[u8]) -> Result<Vec<ListenEntry>, PortGuardError> {
    parse_owner_table(buf, IPV6_ROW_LEN, |row| {
        let mut addr = [0u8; 16];
        addr.copy_from_slice(&row[0..16]);
        ListenEntry {
            port: decode_tcp_port(read_u32(row, 20)),
            pid: read_u32(row, 52),
            loopback_or_wildcard: ipv6_loopback_or_wildcard(&addr),
        }
    })
}

fn parse_owner_table(
    buf: &[u8],
    row_len: usize,
    parse_row: impl Fn(&[u8]) -> ListenEntry,
) -> Result<Vec<ListenEntry>, PortGuardError> {
    if buf.len() < TABLE_HEADER_LEN {
        return Err(PortGuardError::Truncated);
    }
    let count = read_u32(buf, 0) as usize;
    let needed = TABLE_HEADER_LEN
        .checked_add(count.checked_mul(row_len).ok_or(PortGuardError::BadCount)?)
        .ok_or(PortGuardError::BadCount)?;
    if buf.len() < needed {
        return Err(PortGuardError::Truncated);
    }
    let mut rows = Vec::with_capacity(count);
    for index in 0..count {
        let start = TABLE_HEADER_LEN + index * row_len;
        rows.push(parse_row(&buf[start..start + row_len]));
    }
    Ok(rows)
}

fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(buf[offset..offset + 4].try_into().expect("u32 field"))
}

pub fn owners_on_port(entries: &[ListenEntry], port: u16) -> Vec<u32> {
    let mut pids = Vec::new();
    for entry in entries {
        if entry.port == port && entry.loopback_or_wildcard && !pids.contains(&entry.pid) {
            pids.push(entry.pid);
        }
    }
    pids
}

pub fn foreign_pids(expected_pid: u32, owners: &[u32]) -> Vec<u32> {
    owners
        .iter()
        .copied()
        .filter(|pid| *pid != expected_pid)
        .collect()
}

pub fn occupancy_error(port: u16, occupants: &[PortOwner]) -> anyhow::Error {
    let detail = occupants
        .iter()
        .map(|owner| match owner.name.as_deref() {
            Some(name) if !name.is_empty() => format!("{name}（PID {}）", owner.pid),
            _ => format!("PID {}", owner.pid),
        })
        .collect::<Vec<_>>()
        .join("、");
    anyhow!(
        "本地代理端口 {port} 正被其他程序占用（{detail}），已取消连接以免流量走到别的代理。请先退出该程序，或在设置里更换端口"
    )
}

pub async fn verify_listener(port: u16, expected_pid: Option<u32>) -> Result<()> {
    verify_listener_impl(port, expected_pid).await
}

#[cfg(not(windows))]
async fn verify_listener_impl(_port: u16, _expected_pid: Option<u32>) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
async fn verify_listener_impl(port: u16, expected_pid: Option<u32>) -> Result<()> {
    let Some(expected_pid) = expected_pid.filter(|pid| *pid != 0) else {
        tracing::warn!(
            target: "manager",
            "内核 PID 不可用，跳过端口 {port} 归属校验以免误判 TUN 启动失败"
        );
        return Ok(());
    };
    for attempt in 0..QUERY_ATTEMPTS {
        match query_listen_owners(port) {
            Ok(owners) if owners.is_empty() => {
                if attempt + 1 == QUERY_ATTEMPTS {
                    tracing::warn!(
                        target: "manager",
                        "TCP 监听表暂未看到端口 {port}，跳过归属校验"
                    );
                    return Ok(());
                }
                tokio::time::sleep(QUERY_RETRY).await;
            }
            Ok(owners) => {
                let foreign = foreign_pids(expected_pid, &owners);
                if foreign.is_empty() {
                    return Ok(());
                }
                let occupants = foreign
                    .into_iter()
                    .map(|pid| PortOwner {
                        pid,
                        name: process_name(pid),
                    })
                    .collect::<Vec<_>>();
                return Err(occupancy_error(port, &occupants));
            }
            Err(error) => {
                tracing::warn!(
                    target: "manager",
                    "读取 TCP 监听表失败，跳过端口 {port} 归属校验: {error}"
                );
                return Ok(());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn query_listen_owners(port: u16) -> Result<Vec<u32>, String> {
    let mut entries = parse_ipv4_owner_table(&extended_tcp_table(true)?)
        .map_err(|error| format!("IPv4 监听表无法解析: {error:?}"))?;
    match extended_tcp_table(false) {
        Ok(buf) => entries.extend(
            parse_ipv6_owner_table(&buf)
                .map_err(|error| format!("IPv6 监听表无法解析: {error:?}"))?,
        ),
        Err(error) => tracing::debug!(target: "manager", "读取 IPv6 监听表失败: {error}"),
    }
    Ok(owners_on_port(&entries, port))
}

#[cfg(windows)]
fn extended_tcp_table(ipv4: bool) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    let family = if ipv4 { AF_INET } else { AF_INET6 } as u32;
    let mut size = 0u32;
    let first = unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            family,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if first != ERROR_INSUFFICIENT_BUFFER && first != NO_ERROR {
        return Err(format!("查询 TCP 监听表大小失败: {first}"));
    }
    if size == 0 {
        return Ok(0u32.to_le_bytes().to_vec());
    }
    let mut buf = vec![0u8; size as usize];
    let second = unsafe {
        GetExtendedTcpTable(
            buf.as_mut_ptr().cast(),
            &mut size,
            0,
            family,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if second != NO_ERROR {
        return Err(format!("读取 TCP 监听表失败: {second}"));
    }
    buf.truncate(size as usize);
    Ok(buf)
}

#[cfg(windows)]
fn process_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ipv4_row(addr: u32, port: u16, pid: u32) -> Vec<u8> {
        let mut row = vec![0u8; IPV4_ROW_LEN];
        row[4..8].copy_from_slice(&addr.to_le_bytes());
        row[8..12].copy_from_slice(&(port.to_be() as u32).to_le_bytes());
        row[20..24].copy_from_slice(&pid.to_le_bytes());
        row
    }

    fn ipv6_row(addr: [u8; 16], port: u16, pid: u32) -> Vec<u8> {
        let mut row = vec![0u8; IPV6_ROW_LEN];
        row[0..16].copy_from_slice(&addr);
        row[20..24].copy_from_slice(&(port.to_be() as u32).to_le_bytes());
        row[52..56].copy_from_slice(&pid.to_le_bytes());
        row
    }

    fn table(rows: &[Vec<u8>]) -> Vec<u8> {
        let mut buf = (rows.len() as u32).to_le_bytes().to_vec();
        for row in rows {
            buf.extend_from_slice(row);
        }
        buf
    }

    #[test]
    fn matching_kernel_pid_is_accepted() {
        let entries = parse_ipv4_owner_table(&table(&[ipv4_row(LOOPBACK_V4, 7890, 4242)])).unwrap();
        let owners = owners_on_port(&entries, 7890);
        assert_eq!(owners, vec![4242]);
        assert!(foreign_pids(4242, &owners).is_empty());
    }

    #[test]
    fn foreign_pid_is_rejected_with_occupant_detail() {
        let entries = parse_ipv4_owner_table(&table(&[
            ipv4_row(0, 7890, 4242),
            ipv4_row(LOOPBACK_V4, 7890, 99),
        ]))
        .unwrap();
        let owners = owners_on_port(&entries, 7890);
        assert_eq!(foreign_pids(4242, &owners), vec![99]);
        let error = occupancy_error(
            7890,
            &[PortOwner {
                pid: 99,
                name: Some("clash.exe".into()),
            }],
        );
        let text = error.to_string();
        assert!(text.contains("clash.exe"), "{text}");
        assert!(text.contains("PID 99"), "{text}");
        assert!(text.contains("7890"), "{text}");
    }

    #[test]
    fn table_parse_covers_endian_scope_and_truncation() {
        assert_eq!(
            decode_tcp_port(u32::from_le_bytes({
                let mut raw = [0u8; 4];
                raw[..2].copy_from_slice(&7890u16.to_be_bytes());
                raw
            })),
            7890
        );

        let mixed = parse_ipv4_owner_table(&table(&[
            ipv4_row(LOOPBACK_V4, 7890, 1),
            ipv4_row(0, 7890, 2),
            ipv4_row(0x0101_a8c0, 7890, 3),
            ipv4_row(LOOPBACK_V4, 7891, 4),
        ]))
        .unwrap();
        assert_eq!(owners_on_port(&mixed, 7890), vec![1, 2]);

        let mut v6_loopback = [0u8; 16];
        v6_loopback[15] = 1;
        let mut v6_other = [0u8; 16];
        v6_other[15] = 2;
        let v6 = parse_ipv6_owner_table(&table(&[
            ipv6_row([0u8; 16], 7890, 5),
            ipv6_row(v6_loopback, 7890, 6),
            ipv6_row(v6_other, 7890, 7),
        ]))
        .unwrap();
        assert_eq!(owners_on_port(&v6, 7890), vec![5, 6]);

        assert_eq!(
            parse_ipv4_owner_table(&[1, 0, 0]),
            Err(PortGuardError::Truncated)
        );
        let mut truncated = table(&[ipv4_row(LOOPBACK_V4, 7890, 1)]);
        truncated.pop();
        assert_eq!(
            parse_ipv4_owner_table(&truncated),
            Err(PortGuardError::Truncated)
        );
        assert_eq!(parse_ipv4_owner_table(&[]), Err(PortGuardError::Truncated));
        assert!(owners_on_port(&mixed, 1).is_empty());
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn non_windows_verify_is_noop() {
        verify_listener(7890, Some(1)).await.unwrap();
        verify_listener(7890, None).await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_listener_pid_matches_current_process() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        verify_listener(port, Some(std::process::id()))
            .await
            .expect("本进程监听的端口应通过归属校验");
        let error = verify_listener(port, Some(1))
            .await
            .expect_err("其他 PID 应判定为占用");
        let text = error.to_string();
        assert!(text.contains(&std::process::id().to_string()), "{text}");
    }
}
