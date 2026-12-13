//! Reads the OS-level proxy configuration.
//!
//! A read-only port of the `get_system_proxy` paths of the `sysproxy` crate
//! (0.3.0, MIT, https://github.com/zzzgydi/sysproxy-rs). That crate found the
//! macOS network interface through `interfaces` 0.0.8, whose build script pulls
//! in `regex` 0.2 and `thread_local` 0.3, both with security advisories and no
//! fixed release reachable through `sysproxy`. The logic below matches it, with
//! the interface lookup done through `getifaddrs` instead.

use std::fmt;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SystemProxy {
    pub enable: bool,
    pub host: String,
    pub port: u16,
    pub bypass: String,
}

#[derive(Debug)]
#[allow(dead_code)] // Each OS uses only some of the variants.
pub(crate) enum Error {
    ParseStr,
    Io(std::io::Error),
    NetworkInterface,
    Unsupported,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::ParseStr => write!(f, "failed to parse string"),
            Error::Io(e) => write!(f, "{e}"),
            Error::NetworkInterface => write!(f, "failed to get default network interface"),
            Error::Unsupported => write!(f, "system proxy detection is not supported on this OS"),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

#[cfg(target_os = "macos")]
pub(crate) use macos::get_system_proxy;

#[cfg(target_os = "windows")]
pub(crate) use windows::get_system_proxy;

#[cfg(target_os = "linux")]
pub(crate) use linux::get_system_proxy;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(crate) fn get_system_proxy() -> Result<SystemProxy> {
    Err(Error::Unsupported)
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Error, Result, SystemProxy};
    use std::ffi::CStr;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
    use std::process::Command;
    use std::str::from_utf8;

    pub(crate) fn get_system_proxy() -> Result<SystemProxy> {
        let service = default_network_service().or_else(|_| default_network_service_by_ns())?;
        let service = service.as_str();

        let mut socks = get_proxy("socksfirewallproxy", service)?;
        let http = get_proxy("webproxy", service)?;
        let https = get_proxy("securewebproxy", service)?;
        let bypass = get_bypass(service)?;

        socks.bypass = bypass;

        if !socks.enable {
            if http.enable {
                socks.enable = true;
                socks.host = http.host;
                socks.port = http.port;
            }
            if https.enable {
                socks.enable = true;
                socks.host = https.host;
                socks.port = https.port;
            }
        }

        Ok(socks)
    }

    fn networksetup() -> Command {
        Command::new("networksetup")
    }

    fn get_bypass(service: &str) -> Result<String> {
        let output = networksetup().args(["-getproxybypassdomains", service]).output()?;
        let bypass = from_utf8(&output.stdout)
            .or(Err(Error::ParseStr))?
            .split('\n')
            .filter(|s| !s.is_empty())
            .collect::<Vec<&str>>()
            .join(",");
        Ok(bypass)
    }

    fn get_proxy(target: &str, service: &str) -> Result<SystemProxy> {
        let output = networksetup().args([format!("-get{target}").as_str(), service]).output()?;
        let stdout = from_utf8(&output.stdout).or(Err(Error::ParseStr))?;

        let enable = parse(stdout, "Enabled:") == "Yes";
        let host = parse(stdout, "Server:").into();
        let port = parse(stdout, "Port:").parse().or(Err(Error::ParseStr))?;

        Ok(SystemProxy { enable, host, port, bypass: "".into() })
    }

    fn parse<'a>(target: &'a str, key: &str) -> &'a str {
        match target.find(key) {
            Some(idx) => {
                let value = &target[idx + key.len()..];
                let value = match value.find('\n') {
                    Some(end) => &value[..end],
                    None => value,
                };
                value.trim()
            }
            None => "",
        }
    }

    /// The network service whose interface holds the local address used to reach the internet.
    fn default_network_service() -> Result<String> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.connect("1.1.1.1:80")?;
        let ip = socket.local_addr()?.ip();

        match interface_name_for_ip(ip) {
            Some(interface) => get_service_by_device(&interface),
            None => Err(Error::NetworkInterface),
        }
    }

    fn default_network_service_by_ns() -> Result<String> {
        let output = networksetup().arg("-listallnetworkservices").output()?;
        let stdout = from_utf8(&output.stdout).or(Err(Error::ParseStr))?;
        let mut lines = stdout.split('\n');
        lines.next(); // ignore the tips

        // get the first service
        match lines.next() {
            Some(line) => Ok(line.into()),
            None => Err(Error::NetworkInterface),
        }
    }

    fn get_service_by_device(device: &str) -> Result<String> {
        let output = networksetup().arg("-listallhardwareports").output()?;
        let stdout = from_utf8(&output.stdout).or(Err(Error::ParseStr))?;

        let hardware = stdout.split("Ethernet Address:").find_map(|s| {
            let mut hardware = None;
            let mut device_ = None;

            for line in s.split('\n') {
                if let Some(h) = line.strip_prefix("Hardware Port: ") {
                    hardware = Some(h);
                }
                if let Some(d) = line.strip_prefix("Device: ") {
                    device_ = Some(d);
                }
            }

            if device == device_? { hardware } else { None }
        });

        match hardware {
            Some(hardware) => Ok(hardware.into()),
            None => Err(Error::NetworkInterface),
        }
    }

    /// The name of the network interface (e.g. `en0`) that has the given address.
    fn interface_name_for_ip(ip: IpAddr) -> Option<String> {
        let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs fills `addrs` with a linked list that stays valid until
        // freeifaddrs, which is called below on every path once the list was created.
        if unsafe { libc::getifaddrs(&mut addrs) } != 0 {
            return None;
        }

        let mut found = None;
        let mut cur = addrs;
        while !cur.is_null() {
            // SAFETY: `cur` is a non-null node of the list returned by getifaddrs.
            let ifa = unsafe { &*cur };
            if !ifa.ifa_addr.is_null() {
                // SAFETY: `ifa_addr` is non-null and points to a sockaddr whose
                // `sa_family` tells which concrete sockaddr type it is.
                let addr = unsafe {
                    match i32::from((*ifa.ifa_addr).sa_family) {
                        libc::AF_INET => {
                            let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                            Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))))
                        }
                        libc::AF_INET6 => {
                            let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                            Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)))
                        }
                        _ => None,
                    }
                };
                if addr == Some(ip) && !ifa.ifa_name.is_null() {
                    // SAFETY: `ifa_name` is a non-null, NUL-terminated C string.
                    let name = unsafe { CStr::from_ptr(ifa.ifa_name) };
                    found = Some(name.to_string_lossy().into_owned());
                    break;
                }
            }
            cur = ifa.ifa_next;
        }

        // SAFETY: `addrs` came from a successful getifaddrs and is freed once.
        unsafe { libc::freeifaddrs(addrs) };
        found
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_networksetup_output() {
            let out =
                "Enabled: Yes\nServer: proxy.local\nPort: 8080\nAuthenticated Proxy Enabled: 0\n";
            assert_eq!(parse(out, "Enabled:"), "Yes");
            assert_eq!(parse(out, "Server:"), "proxy.local");
            assert_eq!(parse(out, "Port:"), "8080");
            assert_eq!(parse(out, "Missing:"), "");
        }

        #[test]
        fn finds_loopback_interface() {
            let name = interface_name_for_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
            assert_eq!(name.as_deref(), Some("lo0"));
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use super::{Error, Result, SystemProxy};
    use std::net::SocketAddr;
    use std::str::FromStr;
    use winreg::{RegKey, enums};

    const SUB_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";

    pub(crate) fn get_system_proxy() -> Result<SystemProxy> {
        let hkcu = RegKey::predef(enums::HKEY_CURRENT_USER);
        let cur_var = hkcu.open_subkey_with_flags(SUB_KEY, enums::KEY_READ)?;

        let enable = cur_var.get_value::<u32, _>("ProxyEnable")? == 1u32;
        let server = cur_var.get_value::<String, _>("ProxyServer")?;

        let socket = SocketAddr::from_str(&server).or(Err(Error::ParseStr))?;
        let host = socket.ip().to_string();
        let port = socket.port();

        let bypass = cur_var.get_value("ProxyOverride").unwrap_or_default();

        Ok(SystemProxy { enable, host, port, bypass })
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Error, Result, SystemProxy};
    use std::process::Command;
    use std::str::from_utf8;

    const CMD_KEY: &str = "org.gnome.system.proxy";

    pub(crate) fn get_system_proxy() -> Result<SystemProxy> {
        let enable = get_enable()?;

        let mut socks = get_proxy("socks")?;
        let https = get_proxy("https")?;
        let http = get_proxy("http")?;

        if socks.host.is_empty() {
            if !http.host.is_empty() {
                socks.host = http.host;
                socks.port = http.port;
            }
            if !https.host.is_empty() {
                socks.host = https.host;
                socks.port = https.port;
            }
        }

        socks.enable = enable;
        socks.bypass = get_bypass().unwrap_or_default();

        Ok(socks)
    }

    fn gsettings() -> Command {
        Command::new("gsettings")
    }

    fn get_enable() -> Result<bool> {
        let mode = gsettings().args(["get", CMD_KEY, "mode"]).output()?;
        let mode = from_utf8(&mode.stdout).or(Err(Error::ParseStr))?.trim();
        Ok(mode == "'manual'")
    }

    fn get_bypass() -> Result<String> {
        let bypass = gsettings().args(["get", CMD_KEY, "ignore-hosts"]).output()?;
        let bypass = from_utf8(&bypass.stdout).or(Err(Error::ParseStr))?.trim();
        Ok(parse_ignore_hosts(bypass))
    }

    fn parse_ignore_hosts(value: &str) -> String {
        let value = value.strip_prefix('[').unwrap_or(value);
        let value = value.strip_suffix(']').unwrap_or(value);
        value.split(',').map(|h| strip_str(h.trim())).collect::<Vec<&str>>().join(",")
    }

    fn get_proxy(service: &str) -> Result<SystemProxy> {
        let schema = format!("{CMD_KEY}.{service}");

        let host = gsettings().args(["get", schema.as_str(), "host"]).output()?;
        let host = from_utf8(&host.stdout).or(Err(Error::ParseStr))?.trim();
        let host = strip_str(host);

        let port = gsettings().args(["get", schema.as_str(), "port"]).output()?;
        let port = from_utf8(&port.stdout).or(Err(Error::ParseStr))?.trim();
        let port = port.parse().unwrap_or(80u16);

        Ok(SystemProxy { enable: false, host: String::from(host), port, bypass: "".into() })
    }

    fn strip_str(text: &str) -> &str {
        text.strip_prefix('\'').unwrap_or(text).strip_suffix('\'').unwrap_or(text)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_gsettings_values() {
            assert_eq!(strip_str("'proxy.local'"), "proxy.local");
            assert_eq!(strip_str("''"), "");
            assert_eq!(
                parse_ignore_hosts("['localhost', '127.0.0.0/8', '::1']"),
                "localhost,127.0.0.0/8,::1"
            );
        }
    }
}
