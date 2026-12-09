package dev.train0.cc.control.query;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

import java.net.InetAddress;
import java.util.HexFormat;
import org.junit.jupiter.api.Test;

/** Wire layout for source prefixes: IPv4 in the first four bytes, IPv6 in all sixteen. */
class IpFormatTest {

    private static byte[] bytesOf(String literal) throws Exception {
        return InetAddress.getByName(literal).getAddress();
    }

    @Test
    void ipv4UsesTheFirstFourBytesOnly() {
        IpFormat.ParsedAddress parsed = IpFormat.parseAddress("10.1.2.0");
        assertThat(parsed.family()).isEqualTo(4);
        assertThat(parsed.bytes()).hasSize(16);
        assertThat(IpFormat.formatAddress(4, parsed.bytes())).isEqualTo("10.1.2.0");
        assertThat(IpFormat.formatCidr(4, parsed.bytes(), 24)).isEqualTo("10.1.2.0/24");
    }

    @Test
    void ipv4PrefixLengthBoundaries() {
        IpFormat.ParsedAddress parsed = IpFormat.parseAddress("192.168.1.7");
        assertThat(IpFormat.formatCidr(4, parsed.bytes(), 0)).isEqualTo("192.168.1.7/0");
        assertThat(IpFormat.formatCidr(4, parsed.bytes(), 32)).isEqualTo("192.168.1.7/32");
    }

    @Test
    void ipv6UsesAllSixteenBytes() throws Exception {
        byte[] bytes = bytesOf("2001:db8::1");
        assertThat(bytes).hasSize(16);
        assertThat(IpFormat.formatAddress(6, bytes)).isEqualTo("2001:db8::1");
        assertThat(IpFormat.formatCidr(6, bytes, 56)).isEqualTo("2001:db8::1/56");
        assertThat(IpFormat.formatCidr(6, bytes, 128)).isEqualTo("2001:db8::1/128");
        assertThat(IpFormat.formatCidr(6, bytes, 0)).isEqualTo("2001:db8::1/0");
    }

    @Test
    void ipv6RenderingIsRfc5952Style() throws Exception {
        assertThat(IpFormat.formatAddress(6, bytesOf("::"))).isEqualTo("::");
        assertThat(IpFormat.formatAddress(6, bytesOf("::1"))).isEqualTo("::1");
        assertThat(IpFormat.formatAddress(6, bytesOf("2001:db8:0:0:1:0:0:1")))
                .isEqualTo("2001:db8::1:0:0:1");
        // The longest zero run wins; ties are broken by the earlier run.
        assertThat(IpFormat.formatAddress(6, bytesOf("2001:0:0:1:0:0:0:1")))
                .isEqualTo("2001:0:0:1::1");
        assertThat(IpFormat.formatAddress(6, bytesOf("2001:0:0:1:0:0:1:1")))
                .isEqualTo("2001::1:0:0:1:1");
        assertThat(IpFormat.formatAddress(6, bytesOf("2001:DB8:0:0:0:0:0:1")))
                .isEqualTo("2001:db8::1");
    }

    @Test
    void parseAddressRejectsInvalidLiterals() {
        assertThatThrownBy(() -> IpFormat.parseAddress(""))
                .isInstanceOf(TrafficQueryException.class);
        assertThatThrownBy(() -> IpFormat.parseAddress("10.1.2"))
                .isInstanceOf(TrafficQueryException.class);
        assertThatThrownBy(() -> IpFormat.parseAddress("300.1.2.3"))
                .isInstanceOf(TrafficQueryException.class);
        assertThatThrownBy(() -> IpFormat.parseAddress("not-an-ip"))
                .isInstanceOf(TrafficQueryException.class);
        assertThatThrownBy(() -> IpFormat.parseAddress("2001:zz::1"))
                .isInstanceOf(TrafficQueryException.class);
        assertThatThrownBy(() -> IpFormat.parseAddress(null))
                .isInstanceOf(TrafficQueryException.class);
    }

    @Test
    void formatAddressRequiresSixteenBytes() {
        assertThatThrownBy(() -> IpFormat.formatAddress(4, new byte[] {10, 1, 2, 3}))
                .isInstanceOf(IllegalArgumentException.class);
        assertThatThrownBy(() -> IpFormat.formatAddress(6, null))
                .isInstanceOf(IllegalArgumentException.class);
    }

    @Test
    void keyHashRendersAsSixtyFourLowercaseHexChars() {
        byte[] hash = new byte[32];
        for (int i = 0; i < hash.length; i++) {
            hash[i] = (byte) (i * 7);
        }
        String hex = IpFormat.keyHashHex(hash);
        assertThat(hex).hasSize(64).isLowerCase().isEqualTo(HexFormat.of().formatHex(hash));
    }
}
