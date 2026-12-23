//! 秘密管理（设计文档 §6.3：敏感字段进 OS Keyring，数据库只存占位引用）。
//!
//! 通过 [`SecretBackend`] trait 抽象后端，便于测试与无钥匙串环境降级。

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vane_config_ir::ProxyNode;

/// 序列化时敏感字段被替换为该前缀 + key 的占位引用。
/// 前缀沿用旧名：既有数据库的 config_json 里已经写入了这些占位符，改前缀会让历史节点读不出凭据。
pub const SECRET_PREFIX: &str = "$MYPROXY_SECRET:";

/// IR 中属于敏感信息的字段名。
/// 密码（pass 与认证 password）、WireGuard 私钥/预共享私钥（泄露即可冒用节点）、
/// UUID（vmess/vless/tuic 的身份凭据，等同账号密码）。
pub const SECRET_FIELDS: [&str; 5] = [
    "password",
    "obfs_password",
    "private_key",
    "preshared_key",
    "uuid",
];

/// 秘密后端抽象。
pub trait SecretBackend: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;

    /// 探测后端是否可用（写-读-删一次探测条目）。
    ///
    /// 系统凭据管理器不可用时（例如受限账户、企业策略），节点列表会整体读不出来。
    /// 启动时先探测一次，把「后端坏了」和「这台机器没有凭据」区分开。
    fn probe(&self) -> Result<()> {
        Ok(())
    }
}

/// 内存后端：测试与无钥匙串环境降级用（重启即失，节点凭据需重新录入）。
#[derive(Default)]
pub struct MemorySecretBackend(Mutex<HashMap<String, String>>);

/// 取锁；中毒时继续使用内部 map（一次 panic 不应让秘密功能永久不可用）。
fn mem_guard(
    map: &Mutex<HashMap<String, String>>,
) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
    map.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl SecretBackend for MemorySecretBackend {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(mem_guard(&self.0).get(key).cloned())
    }
    fn set(&self, key: &str, value: &str) -> Result<()> {
        mem_guard(&self.0).insert(key.to_string(), value.to_string());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<()> {
        mem_guard(&self.0).remove(key);
        Ok(())
    }
}

/// 读穿缓存装饰器的默认 TTL。
///
/// 覆盖「一次连接/换线的窗口」：候选池成员在该窗口内几乎不变；
/// 窗口外回源，应用外直接改凭据管理器的场景最多滞后 60s。
const CACHE_TTL: Duration = Duration::from_secs(60);

/// 读穿缓存装饰器：把「同一批池成员在每次连接/换线时重复读 DPAPI」收敛为进程内首读。
///
/// 背景：连接路径每次要水合候选池（≤5 个节点 × ≤5 个字段），故障换线重选池再来
/// 一轮；[`KeyringSecretBackend`] 每次 `get` 都是一次真实的 `CredReadW`（DPAPI 解密）。
/// 加一层带 TTL 的读穿缓存后，重复读同一键不再触碰系统凭据管理器。
///
/// 失效规则：
/// - `set` 写穿并刷新缓存（新值立即可见，也解除负缓存）；
/// - `delete` 写穿并清除缓存条目；
/// - TTL 过期回源；错误**不**缓存（每次如实返回，与 [`crate::ttl_cache`] 同一口径）；
/// - `probe` 直接透传（探测必须真实打到后端，探测键不进缓存）。
pub struct CachedSecretBackend {
    inner: Arc<dyn SecretBackend>,
    ttl: Duration,
    cache: Mutex<HashMap<String, CachedEntry>>,
}

#[derive(Clone)]
enum CachedEntry {
    /// 后端确认存在：缓存值本身。
    Present { at: Instant, value: Arc<str> },
    /// 后端确认不存在（负缓存）：避免反复探测缺失的键。
    Missing { at: Instant },
}

impl CachedEntry {
    fn fresh(&self, ttl: Duration) -> bool {
        let at = match self {
            CachedEntry::Present { at, .. } | CachedEntry::Missing { at } => *at,
        };
        at.elapsed() < ttl
    }

    fn value(&self) -> Option<&str> {
        match self {
            CachedEntry::Present { value, .. } => Some(value),
            CachedEntry::Missing { .. } => None,
        }
    }
}

impl CachedSecretBackend {
    pub fn new(inner: Arc<dyn SecretBackend>) -> Self {
        Self::with_ttl(inner, CACHE_TTL)
    }

    pub fn with_ttl(inner: Arc<dyn SecretBackend>, ttl: Duration) -> Self {
        Self {
            inner,
            ttl,
            cache: Mutex::new(HashMap::new()),
        }
    }
}

impl SecretBackend for CachedSecretBackend {
    fn get(&self, key: &str) -> Result<Option<String>> {
        // 先查缓存（锁内不做任何后端 I/O，DPAPI 读可能要几毫秒）。
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.get(key) {
                if entry.fresh(self.ttl) {
                    return Ok(entry.value().map(str::to_owned));
                }
            }
        }
        let value = self.inner.get(key)?;
        let entry = match value.as_deref() {
            Some(v) => CachedEntry::Present {
                at: Instant::now(),
                value: Arc::from(v),
            },
            None => CachedEntry::Missing { at: Instant::now() },
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), entry);
        Ok(value)
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.inner.set(key, value)?;
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
            key.to_string(),
            CachedEntry::Present {
                at: Instant::now(),
                value: Arc::from(value),
            },
        );
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key)?;
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        Ok(())
    }

    /// 直接透传：探测写-读-删的键不进缓存，探测结论必须来自真实后端。
    fn probe(&self) -> Result<()> {
        self.inner.probe()
    }
}

/// OS Keyring 后端：Windows DPAPI / macOS Keychain（设计文档 §6.3）。
pub struct KeyringSecretBackend {
    service: String,
}

impl KeyringSecretBackend {
    pub fn new(service: &str) -> Self {
        Self {
            service: service.to_string(),
        }
    }
}

impl SecretBackend for KeyringSecretBackend {
    fn get(&self, key: &str) -> Result<Option<String>> {
        let entry = keyring::Entry::new(&self.service, key)?;
        match entry.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("读取秘密 {key} 失败")),
        }
    }
    fn set(&self, key: &str, value: &str) -> Result<()> {
        let entry = keyring::Entry::new(&self.service, key)?;
        entry
            .set_password(value)
            .with_context(|| format!("写入秘密 {key} 失败"))
    }
    fn delete(&self, key: &str) -> Result<()> {
        let entry = keyring::Entry::new(&self.service, key)?;
        match entry.delete_credential() {
            Ok(()) => Ok(()),
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e).with_context(|| format!("删除秘密 {key} 失败")),
        }
    }

    /// 写-读-删一次探测条目，确认系统凭据管理器真的可用。
    fn probe(&self) -> Result<()> {
        let probe_key = "__vane_probe__";
        self.set(probe_key, "1")?;
        let read = self.get(probe_key)?;
        let _ = self.delete(probe_key);
        if read.as_deref() != Some("1") {
            anyhow::bail!("系统凭据管理器写入后读不回，判定为不可用");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// DPAPI 文件后端（Windows：不经系统凭据管理器）
// ---------------------------------------------------------------------------

/// Windows 上不依赖系统凭据管理器的秘密后端：整张 `key → value` 表用用户态
/// DPAPI（`CryptProtectData`）加密后落到单个文件。
///
/// 为什么需要它：`CredWrite` 在部分机器上会失败（实测 Win32 error 8 =
/// `ERROR_NOT_ENOUGH_MEMORY`），而 `CredRead` 仍然正常。此时凭据管理器
/// 「读得到、写不进」——已有线路能连（水合只读），但新建线路、订阅刷新、
/// 编辑凭据全部写不进去，`probe()` 的写-读-删也会把可用性误判为不可用。
///
/// 直接走 DPAPI 可绕开 `VaultSvc` 那条写入路径；安全级别与凭据管理器等价
/// （同样绑定「当前 Windows 用户 + 本机」，文件拷走也解不开），代价是需要
/// 自己维护一个加密文件而不是委托给系统。
#[cfg(windows)]
pub struct DpapiFileSecretBackend {
    path: std::path::PathBuf,
    map: Mutex<HashMap<String, String>>,
}

#[cfg(windows)]
impl DpapiFileSecretBackend {
    /// 打开（或首次创建）凭据文件。
    ///
    /// 文件是否存在要分开看：不存在是正常的首次运行；存在却解不开/解析不了
    /// 必须报错——静默当成空表会在下次写入时把用户全部凭据覆盖掉。
    pub fn new(path: impl Into<std::path::PathBuf>) -> Result<Self> {
        let path = path.into();
        let map = match std::fs::read(&path) {
            Ok(bytes) => decode_store(&bytes)
                .with_context(|| format!("打开凭据文件 {} 失败", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("读取凭据文件 {} 失败", path.display()))
            }
        };
        Ok(Self {
            path,
            map: Mutex::new(map),
        })
    }

    /// 把整张表加密后原子替换到磁盘（先写 `.tmp` 再 rename，掉电不会半写）。
    fn persist(path: &std::path::Path, map: &HashMap<String, String>) -> Result<()> {
        let bytes = encode_store(map)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("创建凭据目录 {} 失败", dir.display()))?;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        std::fs::write(&tmp, &bytes)
            .with_context(|| format!("写入凭据文件 {} 失败", tmp.display()))?;
        // Windows 上 std::fs::rename 走 MoveFileEx(MOVEFILE_REPLACE_EXISTING)，可覆盖。
        std::fs::rename(&tmp, path)
            .with_context(|| format!("替换凭据文件 {} 失败", path.display()))?;
        Ok(())
    }
}

#[cfg(windows)]
impl SecretBackend for DpapiFileSecretBackend {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(mem_guard(&self.map).get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        let mut map = mem_guard(&self.map);
        let previous = map.insert(key.to_string(), value.to_string());
        match Self::persist(&self.path, &map) {
            Ok(()) => Ok(()),
            Err(error) => {
                // 落盘失败必须回滚内存：否则内存已更新、磁盘没有，重启后凭据凭空消失。
                match previous {
                    Some(old) => {
                        map.insert(key.to_string(), old);
                    }
                    None => {
                        map.remove(key);
                    }
                }
                Err(error)
            }
        }
    }

    fn delete(&self, key: &str) -> Result<()> {
        let mut map = mem_guard(&self.map);
        let previous = map.remove(key);
        if previous.is_none() {
            return Ok(());
        }
        match Self::persist(&self.path, &map) {
            Ok(()) => Ok(()),
            Err(error) => {
                if let Some(old) = previous {
                    map.insert(key.to_string(), old);
                }
                Err(error)
            }
        }
    }

    /// 写-读-删一次探测条目，验证「真正落盘且能读回」，并还原探测前的状态。
    fn probe(&self) -> Result<()> {
        let probe_key = "__vane_probe__";
        let previous = self.get(probe_key)?;
        self.set(probe_key, "1")?;
        let read = self.get(probe_key)?;
        match previous {
            Some(old) => self.set(probe_key, &old)?,
            None => self.delete(probe_key)?,
        }
        if read.as_deref() != Some("1") {
            anyhow::bail!("凭据文件写入后读不回，判定为不可用");
        }
        Ok(())
    }
}

/// 磁盘格式：`{"v":1,"items":{"<key>":"<value>"}}` 经 DPAPI 加密后的原始字节。
#[cfg(windows)]
fn encode_store(map: &HashMap<String, String>) -> Result<Vec<u8>> {
    let doc = serde_json::json!({ "v": 1, "items": map });
    let plain = serde_json::to_vec(&doc)?;
    dpapi::protect(&plain)
}

#[cfg(windows)]
fn decode_store(cipher: &[u8]) -> Result<HashMap<String, String>> {
    let plain = dpapi::unprotect(cipher)?;
    let doc: Value = serde_json::from_slice(&plain).context("凭据文件内容不是合法 JSON")?;
    let items = doc
        .get("items")
        .and_then(Value::as_object)
        .context("凭据文件缺少 items 字段")?;
    let mut map = HashMap::with_capacity(items.len());
    for (key, value) in items {
        let value = value
            .as_str()
            .with_context(|| format!("凭据文件里 {key} 的值不是字符串"))?;
        map.insert(key.clone(), value.to_string());
    }
    Ok(map)
}

/// 用户态 DPAPI 的最小封装。
#[cfg(windows)]
mod dpapi {
    use anyhow::{Context, Result};
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{LocalFree, HLOCAL};
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    /// 附加熵：把密文再绑定到本应用，别的程序拿到文件也解不开自己的同名数据。
    const ENTROPY: &[u8] = b"Vane.secrets.v1";
    /// 改名前的熵。旧版本写下的 secrets.dat 只能用它解开；只读兼容，新写入一律用 [`ENTROPY`]。
    pub const LEGACY_ENTROPY: &[u8] = b"myProxy.secrets.v1";

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        }
    }

    /// 取走 DPAPI 分配的输出缓冲区。必须 LocalFree，否则每次调用都泄漏。
    unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        let bytes = if out.pbData.is_null() || out.cbData == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec()
        };
        if !out.pbData.is_null() {
            LocalFree(out.pbData as HLOCAL);
        }
        bytes
    }

    pub fn protect(plain: &[u8]) -> Result<Vec<u8>> {
        protect_with(ENTROPY, plain)
    }

    pub fn protect_with(entropy: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
        let input = blob(plain);
        let entropy = blob(entropy);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null::<c_void>(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error()).context("DPAPI 加密凭据失败");
        }
        Ok(unsafe { take(out) })
    }

    pub fn unprotect(cipher: &[u8]) -> Result<Vec<u8>> {
        unprotect_with(ENTROPY, cipher).or_else(|_| unprotect_with(LEGACY_ENTROPY, cipher))
    }

    fn unprotect_with(entropy: &[u8], cipher: &[u8]) -> Result<Vec<u8>> {
        let input = blob(cipher);
        let entropy = blob(entropy);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null::<c_void>(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error()).context("DPAPI 解密凭据失败");
        }
        Ok(unsafe { take(out) })
    }
}

/// 组装本平台默认的秘密后端。
///
/// Windows 走 DPAPI 加密文件（不经系统凭据管理器）；其它平台仍然用 OS 钥匙串。
pub fn platform_secret_backend(
    data_dir: &std::path::Path,
) -> Result<std::sync::Arc<dyn SecretBackend>> {
    #[cfg(windows)]
    {
        Ok(std::sync::Arc::new(DpapiFileSecretBackend::new(
            data_dir.join("secrets.dat"),
        )?))
    }
    #[cfg(not(windows))]
    {
        let _ = data_dir;
        Ok(std::sync::Arc::new(KeyringSecretBackend::new("Vane")))
    }
}

/// 收集一段 JSON 里所有 `$MYPROXY_SECRET:<key>` 占位引用指向的键。
fn collect_secret_refs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for item in map.values() {
                collect_secret_refs(item, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_secret_refs(item, out);
            }
        }
        Value::String(text) => {
            if let Some(key) = text.strip_prefix(SECRET_PREFIX) {
                out.push(key.to_string());
            }
        }
        _ => {}
    }
}

/// 一次性把旧后端里的凭据搬到新后端。
///
/// 只搬数据库里实际引用到的键——凭据的「清单」本来就在 `nodes.config_json`
/// 的占位引用里，不需要枚举系统凭据管理器。已存在的键跳过（幂等）；单个键
/// 读失败只记日志，不阻断启动：旧后端可能已经不可读，那时线路本来也用不了，
/// 没必要让整个应用起不来。
pub fn migrate_secrets_from(
    db: &crate::Database,
    old: &dyn SecretBackend,
    new: &dyn SecretBackend,
) -> Result<usize> {
    let _gate = crate::secret_gate::lock();
    let rows: Vec<String> = db.with_conn(|conn| {
        let mut stmt = conn.prepare("SELECT config_json FROM nodes")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })?;
    let mut keys: Vec<String> = Vec::new();
    for json in &rows {
        if let Ok(value) = serde_json::from_str::<Value>(json) {
            collect_secret_refs(&value, &mut keys);
        }
    }
    keys.sort();
    keys.dedup();
    let mut migrated = 0usize;
    for key in keys {
        match new.get(&key) {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(error) => {
                eprintln!("检查新凭据后端 {key} 失败，跳过: {error:#}");
                continue;
            }
        }
        match old.get(&key) {
            Ok(Some(value)) => match new.set(&key, &value) {
                Ok(()) => migrated += 1,
                Err(error) => eprintln!("迁移凭据 {key} 失败: {error:#}"),
            },
            Ok(None) => {}
            Err(error) => eprintln!("读取旧后端凭据 {key} 失败: {error:#}"),
        }
    }
    Ok(migrated)
}

/// Windows：把系统凭据管理器里的现有凭据搬到 DPAPI 文件后端。
///
/// 旧后端只读——迁移成功后**不删除**凭据管理器里的条目，留作回退。
#[cfg(windows)]
pub fn migrate_from_credential_manager(
    db: &crate::Database,
    new: &dyn SecretBackend,
) -> Result<usize> {
    // 旧版本的服务名是 myProxy，改名不影响已存在的条目：两个名字都扫一遍。
    let mut migrated = 0usize;
    for service in ["Vane", "myProxy"] {
        migrated += migrate_secrets_from(db, &KeyringSecretBackend::new(service), new)?;
    }
    Ok(migrated)
}

fn secret_key(fingerprint: &str, field: &str) -> String {
    format!("node/{fingerprint}/{field}")
}

#[derive(Debug, Clone)]
pub(crate) struct SecretMutation {
    key: String,
    previous: Option<String>,
}

pub(crate) fn snapshot_node_secrets(
    nodes: &[ProxyNode],
    backend: &dyn SecretBackend,
) -> Result<Vec<SecretMutation>> {
    let mut keys = HashSet::new();
    for node in nodes {
        let value = serde_json::to_value(node)?;
        collect_secret_keys(&value, &node.fingerprint(), &mut keys);
    }
    keys.into_iter()
        .map(|key| {
            let previous = backend.get(&key)?;
            Ok(SecretMutation { key, previous })
        })
        .collect()
}

fn collect_secret_keys(value: &Value, fingerprint: &str, keys: &mut HashSet<String>) {
    match value {
        Value::Object(map) => {
            for (field, child) in map {
                if SECRET_FIELDS.contains(&field.as_str())
                    && child.as_str().is_some_and(|value| !value.is_empty())
                {
                    keys.insert(secret_key(fingerprint, field));
                } else {
                    collect_secret_keys(child, fingerprint, keys);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_secret_keys(item, fingerprint, keys);
            }
        }
        _ => {}
    }
}

pub(crate) fn restore_secret_mutations(
    backend: &dyn SecretBackend,
    mutations: &[SecretMutation],
) -> Result<()> {
    let mut errors = Vec::new();
    for mutation in mutations.iter().rev() {
        let result = match mutation.previous.as_deref() {
            Some(value) => backend.set(&mutation.key, value),
            None => backend.delete(&mutation.key),
        };
        if let Err(error) = result {
            errors.push(format!("{}: {error:#}", mutation.key));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(anyhow!("恢复节点凭据失败：{}", errors.join("；")))
    }
}

/// 序列化节点：
pub fn redact_node(
    node: &ProxyNode,
    fingerprint: &str,
    backend: &dyn SecretBackend,
) -> Result<String> {
    let _gate = crate::secret_gate::lock();
    redact_node_unlocked(node, fingerprint, backend)
}

/// 与批量节点事务共用已持有的凭据锁。
#[doc(hidden)]
pub fn redact_node_unlocked(
    node: &ProxyNode,
    fingerprint: &str,
    backend: &dyn SecretBackend,
) -> Result<String> {
    let mut v = serde_json::to_value(node)?;
    redact_value(&mut v, fingerprint, backend)?;
    serde_json::to_string(&v).map_err(Into::into)
}

fn redact_value(v: &mut Value, fingerprint: &str, backend: &dyn SecretBackend) -> Result<()> {
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                if SECRET_FIELDS.contains(&k.as_str()) && val.is_string() {
                    let s = val.as_str().unwrap_or_default();
                    if s.is_empty() {
                        continue;
                    }
                    let key = secret_key(fingerprint, k);
                    backend.set(&key, s)?;
                    *val = Value::String(format!("{SECRET_PREFIX}{key}"));
                } else {
                    redact_value(val, fingerprint, backend)?;
                }
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_value(item, fingerprint, backend)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// 水合失败的可分类原因。
///
/// 分类的意义在调用方：`Missing` 是「这台机器上没有这份凭据」（换机/清理过），
/// 可以换下一个节点；`Backend` 是钥匙串本身不可用，换节点也没用；
/// `Corrupt` 是数据坏了，只能重新导入。
#[derive(Debug, thiserror::Error)]
pub enum HydrateError {
    #[error("凭据缺失：{key}")]
    Missing { key: String },
    #[error("读取系统凭据 {key} 失败：{source}")]
    Backend { key: String, source: anyhow::Error },
    #[error("节点配置损坏：{detail}")]
    Corrupt { detail: String },
}

/// 从占位引用还原节点（读取时水合）。
pub fn hydrate_node(
    json: &str,
    fingerprint: &str,
    backend: &dyn SecretBackend,
) -> Result<ProxyNode> {
    hydrate_node_detailed(json, fingerprint, backend).map_err(Into::into)
}

/// 分类版水合：给「失败后要不要换节点」的判断用。
pub fn hydrate_node_detailed(
    json: &str,
    fingerprint: &str,
    backend: &dyn SecretBackend,
) -> Result<ProxyNode, HydrateError> {
    let mut v: Value = serde_json::from_str(json).map_err(|e| HydrateError::Corrupt {
        detail: e.to_string(),
    })?;
    hydrate_value(&mut v, fingerprint, backend)?;
    serde_json::from_value(v).map_err(|e| HydrateError::Corrupt {
        detail: e.to_string(),
    })
}

fn hydrate_value(
    v: &mut Value,
    fingerprint: &str,
    backend: &dyn SecretBackend,
) -> Result<(), HydrateError> {
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                match val.as_str() {
                    Some(s) if s.starts_with(SECRET_PREFIX) => {
                        let key = &s[SECRET_PREFIX.len()..];
                        // 校验 key 与指纹一致，防止串用
                        let expected = secret_key(fingerprint, k);
                        if key != expected {
                            return Err(HydrateError::Corrupt {
                                detail: format!("秘密引用与节点指纹不匹配: {key}"),
                            });
                        }
                        let secret = backend
                            .get(key)
                            .map_err(|source| HydrateError::Backend {
                                key: key.to_owned(),
                                source,
                            })?
                            .ok_or_else(|| HydrateError::Missing {
                                key: key.to_owned(),
                            })?;
                        *val = Value::String(secret);
                    }
                    _ => hydrate_value(val, fingerprint, backend)?,
                }
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                hydrate_value(item, fingerprint, backend)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// 一次性迁移：历史版本把 private_key 等写进了 config_json 明文，
/// 这里搬进 Keyring 并把 JSON 改回占位引用。返回迁移的字段数，启动时调用。
pub fn migrate_plaintext_secrets(
    db: &crate::Database,
    backend: &dyn SecretBackend,
) -> Result<usize> {
    let _gate = crate::secret_gate::lock();
    let rows: Vec<(String, String)> = db.with_conn(|conn| {
        let mut stmt = conn.prepare("SELECT fingerprint, config_json FROM nodes")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })?;
    let mut migrated = 0usize;
    let mut failed = 0usize;
    for (fingerprint, json) in rows {
        let Ok(mut v) = serde_json::from_str::<Value>(&json) else {
            continue;
        };
        if migrate_plaintext_value(&mut v, &fingerprint, backend, &mut migrated, &mut failed) {
            let new_json = serde_json::to_string(&v)?;
            db.with_conn(|conn| {
                conn.execute(
                    "UPDATE nodes SET config_json = ?1 WHERE fingerprint = ?2",
                    rusqlite::params![new_json, fingerprint],
                )?;
                Ok(())
            })?;
        }
    }
    if failed > 0 {
        return Err(anyhow!(
            "{failed} 个敏感字段写入系统凭据管理器失败，仍保留在数据库中"
        ));
    }
    Ok(migrated)
}

/// 递归把明文敏感字段替换成占位引用；返回是否有改动。
/// Keyring 写入失败时保持明文并计入 `failed`，由调用方显式报错（不能静默）。
fn migrate_plaintext_value(
    v: &mut Value,
    fingerprint: &str,
    backend: &dyn SecretBackend,
    migrated: &mut usize,
    failed: &mut usize,
) -> bool {
    let mut changed = false;
    if let Value::Object(map) = v {
        for (k, val) in map.iter_mut() {
            if SECRET_FIELDS.contains(&k.as_str()) {
                if let Some(s) = val.as_str() {
                    if !s.is_empty() && !s.starts_with(SECRET_PREFIX) {
                        let key = secret_key(fingerprint, k);
                        match backend.set(&key, s) {
                            Ok(()) => {
                                *val = Value::String(format!("{SECRET_PREFIX}{key}"));
                                *migrated += 1;
                                changed = true;
                            }
                            Err(error) => {
                                // 保持明文，但必须让上层知道：静默失败会让人误以为已加密。
                                eprintln!("迁移敏感字段 {key} 失败，保留明文: {error:#}");
                                *failed += 1;
                            }
                        }
                    }
                }
            } else if migrate_plaintext_value(val, fingerprint, backend, migrated, failed) {
                changed = true;
            }
        }
    } else if let Value::Array(items) = v {
        for item in items.iter_mut() {
            if migrate_plaintext_value(item, fingerprint, backend, migrated, failed) {
                changed = true;
            }
        }
    }
    changed
}

/// 删除一个节点的全部秘密。
///
/// 删除失败必须上报：凭据残留在系统凭据管理器里既不干净也不安全，
/// 而调用方以前拿不到任何失败信息（`let _ =` 全吞）。
pub fn purge_node_secrets(fingerprint: &str, backend: &dyn SecretBackend) -> Result<()> {
    let _gate = crate::secret_gate::lock();
    purge_node_secrets_unlocked(fingerprint, backend)
}

#[doc(hidden)]
pub fn purge_node_secrets_unlocked(fingerprint: &str, backend: &dyn SecretBackend) -> Result<()> {
    let mut failed: Vec<String> = Vec::new();
    for field in SECRET_FIELDS {
        let key = secret_key(fingerprint, field);
        if let Err(error) = backend.delete(&key) {
            failed.push(format!("{key}: {error:#}"));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "删除节点 {fingerprint} 的凭据失败（{} 项）：{}",
            failed.len(),
            failed.join("；")
        ))
    }
}

/// 一次性迁移：旧指纹（DefaultHasher 16 hex）→ 新指纹（SHA-256 截断 32 hex）。
/// 同步改写 Keyring 键名 `node/{fp}/{field}`（get旧→set新→delete旧）。
/// 返回迁移的节点数，启动时调用。
pub fn migrate_fingerprints(db: &crate::Database, backend: &dyn SecretBackend) -> Result<usize> {
    let _gate = crate::secret_gate::lock();
    // 旧格式：16 hex 字符；新格式：32 hex 字符。只迁移旧格式。
    let rows: Vec<(i64, String, String)> = db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, fingerprint, config_json FROM nodes WHERE LENGTH(fingerprint) = 16",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })?;
    let mut migrated = 0usize;
    let mut failed = 0usize;
    for (id, old_fp, json) in rows {
        // 从 config_json 水合节点，重算新指纹
        let node = match hydrate_node(&json, &old_fp, backend) {
            Ok(n) => n,
            Err(e) => {
                eprintln!("指纹迁移：节点 {id} 水合失败，跳过: {e:#}");
                failed += 1;
                continue;
            }
        };
        let new_fp = node.fingerprint();
        if new_fp == old_fp {
            continue;
        }
        // 先把全部秘密复制到新键；任一失败就整行跳过（旧键与旧指纹都保留），
        // 否则数据库指向新键、旧键又被删掉，节点凭据将永久丢失。
        let mut copied: Vec<String> = Vec::new();
        let mut copy_failed = false;
        for field in SECRET_FIELDS {
            let old_key = secret_key(&old_fp, field);
            let new_key = secret_key(&new_fp, field);
            match backend.get(&old_key) {
                Ok(Some(val)) => match backend.set(&new_key, &val) {
                    Ok(()) => copied.push(old_key),
                    Err(e) => {
                        eprintln!("指纹迁移：节点 {id} 复制 {field} 失败，跳过该节点: {e:#}");
                        copy_failed = true;
                        break;
                    }
                },
                Ok(None) => {}
                Err(e) => {
                    eprintln!("指纹迁移：节点 {id} 读取 {field} 失败，跳过该节点: {e:#}");
                    copy_failed = true;
                    break;
                }
            }
        }
        if copy_failed {
            failed += 1;
            continue;
        }
        // 全部复制成功后才删除旧键
        for old_key in &copied {
            let _ = backend.delete(old_key);
        }
        // 更新数据库中的指纹与 config_json（占位引用里的 fp 也要改）
        let new_json = json.replace(&old_fp, &new_fp);
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE nodes SET fingerprint = ?1, config_json = ?2 WHERE id = ?3",
                rusqlite::params![new_fp, new_json, id],
            )?;
            Ok(())
        })?;
        migrated += 1;
    }
    if failed > 0 {
        return Err(anyhow!("{failed} 个节点指纹迁移失败，已保留旧指纹与旧凭据"));
    }
    Ok(migrated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::mem_secrets;

    fn sample() -> ProxyNode {
        ProxyNode {
            name: "n".into(),
            protocol: vane_config_ir::ProtocolKind::Trojan,
            server: "1.2.3.4".into(),
            port: 443,
            password: Some("top-{{SECRET_kcyxwrzb}}".into()),
            obfs_password: Some("ob".into()),
            ..Default::default()
        }
    }

    #[test]
    fn redact_and_hydrate_roundtrip() {
        let backend = mem_secrets();
        let n = sample();
        let fp = n.fingerprint();
        let stored = redact_node(&n, &fp, &*backend).unwrap();
        assert!(
            !stored.contains("top-{{SECRET_kcyxwrzb}}"),
            "明文password不得落库"
        );
        assert!(stored.contains(SECRET_PREFIX));

        let back = hydrate_node(&stored, &fp, &*backend).unwrap();
        assert_eq!(back, n);
    }

    #[test]
    fn fingerprint_mismatch_rejected() {
        let backend = mem_secrets();
        let n = sample();
        let fp = n.fingerprint();
        let stored = redact_node(&n, &fp, &*backend).unwrap();
        assert!(hydrate_node(&stored, "deadbeefdeadbeef", &*backend).is_err());
    }

    #[test]
    fn missing_secret_is_error() {
        let backend = mem_secrets();
        let n = sample();
        let fp = n.fingerprint();
        let stored = redact_node(&n, &fp, &*backend).unwrap();
        backend.delete(&format!("node/{fp}/password")).unwrap();
        assert!(hydrate_node(&stored, &fp, &*backend).is_err());
    }

    #[test]
    fn wireguard_keys_are_secret_fields() {
        assert!(SECRET_FIELDS.contains(&"private_key"));
        assert!(SECRET_FIELDS.contains(&"preshared_key"));
    }

    #[test]
    fn migrates_plaintext_secrets_to_keyring() {
        let db = crate::test_util::mem_db();
        let backend = mem_secrets();
        // 历史明文：WireGuard 私钥直接躺在 config_json 里
        let json = r#"{"name":"wg","protocol":"wireguard","private_key":"SECRETKEY","preshared_key":"PSK"}"#;
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO nodes(fingerprint, name, protocol, config_json, alive, created_at) VALUES ('fp1','wg','wireguard',?1,1,0)",
                [json],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(migrate_plaintext_secrets(&db, &*backend).unwrap(), 2);
        // 幂等：再跑一次无事发生
        assert_eq!(migrate_plaintext_secrets(&db, &*backend).unwrap(), 0);
        let stored: String = db
            .with_conn(|conn| {
                let mut stmt =
                    conn.prepare("SELECT config_json FROM nodes WHERE fingerprint='fp1'")?;
                let v: String = stmt.query_row([], |r| r.get(0))?;
                Ok(v)
            })
            .unwrap();
        assert!(!stored.contains("SECRETKEY"));
        assert!(stored.contains(SECRET_PREFIX));
        assert_eq!(
            backend.get("node/fp1/private_key").unwrap().as_deref(),
            Some("SECRETKEY")
        );
    }

    /// 计数后端：统计真实打到内层后端的 get/set/delete/probe 次数。
    struct CountingBackend {
        inner: MemorySecretBackend,
        gets: std::sync::atomic::AtomicUsize,
        sets: std::sync::atomic::AtomicUsize,
        deletes: std::sync::atomic::AtomicUsize,
        probes: std::sync::atomic::AtomicUsize,
    }

    impl CountingBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: MemorySecretBackend::default(),
                gets: std::sync::atomic::AtomicUsize::new(0),
                sets: std::sync::atomic::AtomicUsize::new(0),
                deletes: std::sync::atomic::AtomicUsize::new(0),
                probes: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    impl SecretBackend for CountingBackend {
        fn get(&self, key: &str) -> Result<Option<String>> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get(key)
        }
        fn set(&self, key: &str, value: &str) -> Result<()> {
            self.sets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.set(key, value)
        }
        fn delete(&self, key: &str) -> Result<()> {
            self.deletes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.delete(key)
        }
        fn probe(&self) -> Result<()> {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.probe()
        }
    }

    #[test]
    fn cached_backend_hits_cache_within_ttl() {
        let inner = CountingBackend::new();
        let cached = CachedSecretBackend::with_ttl(inner.clone(), Duration::from_secs(60));

        assert_eq!(cached.get("k").unwrap(), None);
        assert_eq!(cached.get("k").unwrap(), None);
        assert_eq!(
            inner.gets.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "TTL 内重复读同一键只应回源一次（含负缓存）"
        );

        cached.set("k", "v1").unwrap();
        // set 写穿 + 缓存刷新：读新值不再回源
        assert_eq!(cached.get("k").unwrap().as_deref(), Some("v1"));
        assert_eq!(
            inner.gets.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "set 之后的读应该命中写穿的新值"
        );
        assert_eq!(cached.get("k").unwrap().as_deref(), Some("v1"));
        assert_eq!(
            inner.gets.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "缓存命中不应回源"
        );
        assert_eq!(
            inner.sets.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "set 必须写穿到内层后端"
        );

        cached.delete("k").unwrap();
        assert_eq!(cached.get("k").unwrap(), None);
        assert_eq!(
            inner.gets.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "delete 清缓存后应回源确认不存在"
        );
        assert_eq!(
            inner.deletes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "delete 必须写穿到内层后端"
        );
    }

    #[test]
    fn cached_backend_reloads_after_ttl_expiry() {
        let inner = CountingBackend::new();
        // TTL = 0：每次读都过期回源
        let cached = CachedSecretBackend::with_ttl(inner.clone(), Duration::ZERO);
        assert_eq!(cached.get("k").unwrap(), None);
        inner.inner.set("k", "late").unwrap();
        assert_eq!(cached.get("k").unwrap().as_deref(), Some("late"));
        assert_eq!(
            inner.gets.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "TTL 过期后必须回源"
        );
    }

    #[test]
    fn cached_backend_probe_passes_through() {
        // probe 必须真实打到内层，不能被缓存掩盖（探测结论必须来自真实后端）。
        let inner = CountingBackend::new();
        let cached = CachedSecretBackend::with_ttl(inner.clone(), Duration::from_secs(60));
        assert!(cached.probe().is_ok());
        assert_eq!(
            inner.probes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "probe 必须透传到内层后端"
        );
    }

    /// 迁移只搬数据库实际引用到的键，且幂等。
    #[test]
    fn migrate_secrets_from_moves_only_referenced_keys() {
        let db = crate::test_util::mem_db();
        let old = MemorySecretBackend::default();
        let new = MemorySecretBackend::default();
        let json = format!(
            r#"{{"name":"n","protocol":"trojan","server":"1.2.3.4","port":443,"password":"{SECRET_PREFIX}node/fp1/password"}}"#
        );
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO nodes(fingerprint, name, protocol, config_json, alive, created_at) \
                 VALUES ('fp1','n','trojan',?1,1,0)",
                [&json],
            )?;
            Ok(())
        })
        .unwrap();
        old.set("node/fp1/password", "secret-value").unwrap();
        old.set("node/fp1/unreferenced", "must-not-move").unwrap();

        assert_eq!(migrate_secrets_from(&db, &old, &new).unwrap(), 1);
        assert_eq!(
            new.get("node/fp1/password").unwrap().as_deref(),
            Some("secret-value")
        );
        assert!(
            new.get("node/fp1/unreferenced").unwrap().is_none(),
            "没被引用的键不该搬过来"
        );
        // 幂等：再跑一次无事发生
        assert_eq!(migrate_secrets_from(&db, &old, &new).unwrap(), 0);
    }

    #[cfg(windows)]
    fn temp_store(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("vane-dpapi-test").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("secrets.dat")
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_backend_roundtrip_survives_reopen() {
        let path = temp_store("roundtrip");
        {
            let backend = DpapiFileSecretBackend::new(&path).unwrap();
            backend.probe().unwrap();
            backend.set("node/abc/password", "p@ss-中文-42").unwrap();
            assert_eq!(
                backend.get("node/abc/password").unwrap().as_deref(),
                Some("p@ss-中文-42")
            );
        }
        // 重新打开：内容必须还在（真的落盘，且能解回原文）
        let reopened = DpapiFileSecretBackend::new(&path).unwrap();
        assert_eq!(
            reopened.get("node/abc/password").unwrap().as_deref(),
            Some("p@ss-中文-42")
        );
        reopened.delete("node/abc/password").unwrap();
        let again = DpapiFileSecretBackend::new(&path).unwrap();
        assert!(again.get("node/abc/password").unwrap().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_backend_reads_legacy_entropy_file() {
        let path = temp_store("legacy-entropy");
        let mut map = HashMap::new();
        map.insert("node/abc/password".to_string(), "legacy".to_string());
        let doc = serde_json::json!({ "v": 1, "items": map });
        let plain = serde_json::to_vec(&doc).unwrap();
        let cipher = dpapi::protect_with(dpapi::LEGACY_ENTROPY, &plain).unwrap();
        std::fs::write(&path, cipher).unwrap();

        let backend = DpapiFileSecretBackend::new(&path).unwrap();
        assert_eq!(
            backend.get("node/abc/password").unwrap().as_deref(),
            Some("legacy")
        );
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_backend_never_writes_plaintext() {
        let path = temp_store("ciphertext");
        let backend = DpapiFileSecretBackend::new(&path).unwrap();
        backend
            .set("node/abc/password", "SUPER-SECRET-PLAINTEXT")
            .unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert!(
            !raw.windows(9).any(|window| window == b"SUPER-SEC"),
            "凭据文件里不得出现明文"
        );
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_probe_succeeds_and_leaves_no_residue() {
        let path = temp_store("probe");
        let backend = DpapiFileSecretBackend::new(&path).unwrap();
        backend.probe().unwrap();
        assert!(backend.get("__vane_probe__").unwrap().is_none());
    }

    /// 损坏/无法解密的文件必须报错：静默当成空表会在下次写入时覆盖用户全部凭据。
    #[cfg(windows)]
    #[test]
    fn dpapi_corrupt_file_is_error_not_empty() {
        let path = temp_store("corrupt");
        std::fs::write(&path, b"not-a-ciphertext").unwrap();
        assert!(DpapiFileSecretBackend::new(&path).is_err());
    }
}
