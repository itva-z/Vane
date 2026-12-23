use vane_storage::{settings::SettingsRepository, Database};

pub fn load(db: &Database) -> Result<u16, String> {
    match SettingsRepository::new(db)
        .get("proxy.port")
        .map_err(|e| e.to_string())?
    {
        None => Ok(7890),
        Some(value) => validate(value.parse().map_err(|_| "保存的代理端口无效")?),
    }
}

pub fn validate(port: u32) -> Result<u16, String> {
    if !(1..=65535).contains(&port) {
        return Err("端口必须为 1–65535 的整数".into());
    }
    Ok(port as u16)
}

pub fn save(db: &Database, port: u16) -> Result<(), String> {
    validate(port as u32)?;
    let _tcp = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .map_err(|e| format!("端口 {port} 无法使用（可能已被占用）: {e}"))?;
    let _udp = std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .map_err(|e| format!("UDP 端口 {port} 无法使用: {e}"))?;
    SettingsRepository::new(db)
        .set("proxy.port", &port.to_string())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn boundaries() {
        assert!(validate(0).is_err());
        assert!(validate(65536).is_err());
        assert_eq!(validate(65535).unwrap(), 65535);
    }
    #[test]
    fn persists_and_rejects_busy_port_without_changing_setting() {
        let db = Database::open(":memory:").unwrap();
        assert_eq!(load(&db).unwrap(), 7890);
        SettingsRepository::new(&db)
            .set("proxy.port", "9000")
            .unwrap();
        assert_eq!(load(&db).unwrap(), 9000);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(save(&db, listener.local_addr().unwrap().port()).is_err());
        assert_eq!(load(&db).unwrap(), 9000);
    }
}
