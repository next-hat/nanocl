use vpnkitrc::stubs::{VpnKitPort, VpnKitProtocol};

/// ncproxy forwards a public host port to the same loopback port in the VM.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ProxyPort {
  Tcp(u16),
  Udp(u16),
}

impl ProxyPort {
  pub(super) fn from_forward(port: &VpnKitPort) -> Option<Self> {
    if port.out_ip.as_deref() != Some("0.0.0.0")
      || port.in_ip.as_deref() != Some("127.0.0.1")
      || port.out_port != port.in_port
    {
      return None;
    }
    let number = port.out_port?.try_into().ok()?;
    match port.proto.as_ref()? {
      VpnKitProtocol::TCP => Some(Self::Tcp(number)),
      VpnKitProtocol::UDP => Some(Self::Udp(number)),
      VpnKitProtocol::UNIX => None,
    }
  }
}

impl From<ProxyPort> for VpnKitPort {
  fn from(port: ProxyPort) -> Self {
    let (protocol, number) = match port {
      ProxyPort::Tcp(port) => (VpnKitProtocol::TCP, port),
      ProxyPort::Udp(port) => (VpnKitProtocol::UDP, port),
    };
    Self {
      proto: Some(protocol),
      out_ip: Some("0.0.0.0".into()),
      out_port: Some(number.into()),
      in_ip: Some("127.0.0.1".into()),
      in_port: Some(number.into()),
      ..Default::default()
    }
  }
}
