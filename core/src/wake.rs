//! Wake-on-LAN.

use std::net::UdpSocket;

fn magic_packet(mac: [u8; 6]) -> Vec<u8> {
    let mut packet = vec![0xFF; 6];
    packet.extend(mac.repeat(16));
    packet
}

/// Sends a magic packet for `mac` to this network's broadcast address.
pub fn wake(mac: [u8; 6]) -> bool {
    let packet = magic_packet(mac);
    let send = || -> std::io::Result<()> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.set_broadcast(true)?;
        for port in [9, 7] {
            socket.send_to(&packet, ("255.255.255.255", port))?;
        }
        Ok(())
    };
    send().inspect_err(|err| tracing::warn!("sending wake-on-LAN packet: {err}")).is_ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn packet_is_six_ff_then_the_address_sixteen_times() {
        let packet = super::magic_packet([1, 2, 3, 4, 5, 6]);
        assert_eq!(packet.len(), 102);
        assert_eq!(packet[..12], [255, 255, 255, 255, 255, 255, 1, 2, 3, 4, 5, 6]);
        assert_eq!(packet[96..], [1, 2, 3, 4, 5, 6]);
    }
}
