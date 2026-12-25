package org.fordpilink.location;

/** Why a request was not carried out, as the daemon is told. */
final class Refusal extends Exception {
    private static final long serialVersionUID = 1L;

    static final String NOT_FOUND = "not_found";
    static final String UNAVAILABLE = "unavailable";
    static final String INVALID = "invalid";
    static final String INTERNAL = "internal";

    final String kind;

    /** The message must not contain anything from a screen. */
    Refusal(String kind, String message) {
        super(message);
        this.kind = kind;
    }
}
