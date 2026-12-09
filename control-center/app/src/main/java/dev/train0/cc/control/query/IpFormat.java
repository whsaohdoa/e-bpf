package dev.train0.cc.control.query;

import java.net.Inet6Address;
import java.net.InetAddress;
import java.net.UnknownHostException;
import java.util.HexFormat;
import java.util.regex.Pattern;

/**
 * Pure helpers for the source-prefix wire layout: IPv4 lives in the first 4 bytes of a 16 byte value
 * (the remaining bytes are zero), IPv6 uses all 16 bytes. Rendering is deterministic so that Java-side
 * keys and SQL-side grouping agree.
 */
final class IpFormat {

    private static final Pattern IPV4_OCTET = Pattern.compile("25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9]");
    private static final Pattern IPV6_LITERAL = Pattern.compile("[0-9A-Fa-f:.]+");
    private static final HexFormat HEX = HexFormat.of();

    private IpFormat() {
    }

    record ParsedAddress(int family, byte[] bytes) {
    }

    /** Parses an IPv4/IPv6 literal into the 16 byte source-prefix layout. */
    static ParsedAddress parseAddress(String literal) {
        String value = literal == null ? "" : literal.trim();
        if (value.isEmpty()) {
            throw TrafficQueryException.invalidRange("dst_addr must be an IPv4 or IPv6 address");
        }
        if (!value.contains(":")) {
            return new ParsedAddress(4, parseIpv4(value));
        }
        return new ParsedAddress(6, parseIpv6(value));
    }

    private static byte[] parseIpv4(String literal) {
        String[] parts = literal.split("\\.", -1);
        if (parts.length != 4) {
            throw TrafficQueryException.invalidRange("dst_addr must be an IPv4 or IPv6 address");
        }
        byte[] result = new byte[16];
        for (int i = 0; i < 4; i++) {
            if (!IPV4_OCTET.matcher(parts[i]).matches()) {
                throw TrafficQueryException.invalidRange("dst_addr must be an IPv4 or IPv6 address");
            }
            result[i] = (byte) Integer.parseInt(parts[i]);
        }
        return result;
    }

    private static byte[] parseIpv6(String literal) {
        if (!IPV6_LITERAL.matcher(literal).matches()) {
            throw TrafficQueryException.invalidRange("dst_addr must be an IPv4 or IPv6 address");
        }
        try {
            InetAddress address = InetAddress.getByName(literal);
            if (!(address instanceof Inet6Address)) {
                throw TrafficQueryException.invalidRange("dst_addr must be an IPv4 or IPv6 address");
            }
            return address.getAddress();
        } catch (UnknownHostException ex) {
            throw TrafficQueryException.invalidRange("dst_addr must be an IPv4 or IPv6 address");
        }
    }

    static String formatAddress(int family, byte[] bytes) {
        if (bytes == null || bytes.length != 16) {
            throw new IllegalArgumentException("address must be 16 bytes");
        }
        if (family == 4) {
            return formatIpv4(bytes);
        }
        return formatIpv6(bytes);
    }

    static String formatCidr(int family, byte[] bytes, int bits) {
        return formatAddress(family, bytes) + "/" + bits;
    }

    static String keyHashHex(byte[] keyHash) {
        return HEX.formatHex(keyHash);
    }

    private static String formatIpv4(byte[] bytes) {
        return (bytes[0] & 0xff) + "." + (bytes[1] & 0xff) + "." + (bytes[2] & 0xff) + "." + (bytes[3] & 0xff);
    }

    /** RFC 5952 style output: lowercase, no leading zeros, longest zero run compressed to {@code ::}. */
    private static String formatIpv6(byte[] bytes) {
        int[] groups = new int[8];
        for (int i = 0; i < 8; i++) {
            groups[i] = ((bytes[2 * i] & 0xff) << 8) | (bytes[2 * i + 1] & 0xff);
        }
        int bestStart = -1;
        int bestLength = 0;
        int index = 0;
        while (index < 8) {
            if (groups[index] != 0) {
                index++;
                continue;
            }
            int end = index;
            while (end < 8 && groups[end] == 0) {
                end++;
            }
            if (end - index > bestLength) {
                bestStart = index;
                bestLength = end - index;
            }
            index = end;
        }
        StringBuilder out = new StringBuilder(39);
        int position = 0;
        while (position < 8) {
            if (position == bestStart && bestLength >= 2) {
                out.append("::");
                position += bestLength;
                continue;
            }
            if (!out.isEmpty() && out.charAt(out.length() - 1) != ':') {
                out.append(':');
            }
            out.append(Integer.toHexString(groups[position]));
            position++;
        }
        return out.toString();
    }
}
