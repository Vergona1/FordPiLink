package org.fordpilink.location;

/** Where the daemon listens for the screen link, and the token it expects. */
final class ControlTarget {
    final String host;
    final int port;
    final String token;

    private ControlTarget(String host, int port, String token) {
        this.host = host;
        this.port = port;
        this.token = token;
    }

    /**
     * Null unless the host is a private IPv4 address, as the container's
     * bridge has, and the token is 64 hex digits. Screens go to this address,
     * so no name that something else could answer for is accepted.
     */
    static ControlTarget of(String host, int port, String token) {
        if (host == null || token == null || port < 1 || port > 65535
                || !isPrivate(host) || !token.matches("[0-9a-fA-F]{64}")) {
            return null;
        }
        return new ControlTarget(host, port, token);
    }

    private static boolean isPrivate(String host) {
        if (!host.matches("(0|[1-9][0-9]{0,2})(\\.(0|[1-9][0-9]{0,2})){3}")) {
            return false;
        }
        String[] parts = host.split("\\.");
        int[] ip = new int[4];
        for (int i = 0; i < 4; i++) {
            ip[i] = Integer.parseInt(parts[i]);
            if (ip[i] > 255) {
                return false;
            }
        }
        return ip[0] == 10 || (ip[0] == 172 && ip[1] >= 16 && ip[1] <= 31)
                || (ip[0] == 192 && ip[1] == 168);
    }

    boolean sameAs(ControlTarget other) {
        return other != null && port == other.port && host.equals(other.host)
                && token.equals(other.token);
    }
}
