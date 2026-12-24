package org.fordpilink.location;

/** Reads gpsd's UTC timestamps, {@code YYYY-MM-DDTHH:MM:SS[.sss]Z}. */
final class IsoTime {
    /** Returned for text that is not such a timestamp. */
    static final long INVALID = -1;

    private static final String SHAPE = "dddd-dd-ddTdd:dd:dd";

    private IsoTime() {}

    /** Unix time in milliseconds, or {@link #INVALID}. */
    static long parseMillis(String text) {
        int length = text.length();
        if (length < 20 || text.charAt(length - 1) != 'Z') {
            return INVALID;
        }
        for (int i = 0; i < SHAPE.length(); i++) {
            char want = SHAPE.charAt(i);
            char have = text.charAt(i);
            if (want == 'd' ? !isDigit(have) : have != want) {
                return INVALID;
            }
        }
        int year = Integer.parseInt(text.substring(0, 4));
        int month = Integer.parseInt(text.substring(5, 7));
        int day = Integer.parseInt(text.substring(8, 10));
        int hour = Integer.parseInt(text.substring(11, 13));
        int minute = Integer.parseInt(text.substring(14, 16));
        int second = Integer.parseInt(text.substring(17, 19));
        // Second 60 is a leap second.
        if (year < 1970 || month < 1 || month > 12 || day < 1
                || day > daysInMonth(year, month)
                || hour > 23 || minute > 59 || second > 60) {
            return INVALID;
        }
        int millis = 0;
        if (length > 20) {
            if (text.charAt(19) != '.' || length == 21) {
                return INVALID;
            }
            int scale = 100;
            for (int i = 20; i < length - 1; i++) {
                char c = text.charAt(i);
                if (!isDigit(c)) {
                    return INVALID;
                }
                millis += (c - '0') * scale;
                scale /= 10;
            }
        }
        long days = 0;
        for (int y = 1970; y < year; y++) {
            days += isLeap(y) ? 366 : 365;
        }
        for (int m = 1; m < month; m++) {
            days += daysInMonth(year, m);
        }
        days += day - 1;
        return ((days * 24 + hour) * 60 + minute) * 60000L + second * 1000L + millis;
    }

    private static boolean isDigit(char c) {
        return c >= '0' && c <= '9';
    }

    private static boolean isLeap(int year) {
        return year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    }

    private static int daysInMonth(int year, int month) {
        switch (month) {
            case 2:
                return isLeap(year) ? 29 : 28;
            case 4:
            case 6:
            case 9:
            case 11:
                return 30;
            default:
                return 31;
        }
    }
}
