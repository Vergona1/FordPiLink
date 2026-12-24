# shellcheck shell=bash
# Pure text edits used by install.sh, uninstall.sh and waydroid-setup.sh.
# Every function reads stdin and writes stdout, touches no file, and gives the
# same result when it is applied twice. deploy/tests/run.sh covers them.

FPL_BEGIN='# BEGIN fordpilink (managed by deploy/install.sh, do not edit inside)'
FPL_END='# END fordpilink'
FPL_OFF='#fordpilink-off# '

# Removes our block and re-enables the lines we had commented out.
config_txt_strip() {
    awk -v b="$FPL_BEGIN" -v e="$FPL_END" -v off="$FPL_OFF" '
        { sub(/\r$/, "") }
        $0 == b { skip = 1; next }
        $0 == e { skip = 0; next }
        skip { next }
        index($0, off) == 1 { $0 = substr($0, length(off) + 1) }
        { print }
    '
}

# config_txt_apply <lines>: comments out settings that clash with ours in the
# sections a Pi 5 reads ([all], [pi5], no section) and appends our block.
# Other sections, such as the stock [cm5] dwc2 line, are left alone.
config_txt_apply() {
    config_txt_strip | FPL_LINES=$1 awk -v b="$FPL_BEGIN" -v e="$FPL_END" -v off="$FPL_OFF" '
        BEGIN { ours = 1; lines = ENVIRON["FPL_LINES"] }
        /^[ \t]*\[/ {
            s = $0; gsub(/[ \t]/, "", s)
            ours = (s == "[all]" || s == "[pi5]")
        }
        {
            clash = 0
            if (ours) {
                if ($0 ~ /^[ \t]*dtoverlay=(dwc2|carlink-dwc2|carlink-usb)([,: \t]|$)/) clash = 1
                if (lines ~ /vc4-kms-v3d/ && $0 ~ /^[ \t]*dtoverlay=vc4-kms-v3d/) clash = 1
                if (lines ~ /(^|\n)kernel=/ && $0 ~ /^[ \t]*kernel=/) clash = 1
            }
            print (clash ? off : "") $0
        }
        END { print b; print "[all]"; print lines; print e }
    '
}

# cmdline_edit [+word | -word]...: cmdline.txt is a single line of words.
# "+key=value" replaces an existing "key=..." word; "-word" removes exactly it.
cmdline_edit() {
    FPL_EDITS=$* awk '
        { sub(/\r$/, "") }
        NF && !seen {
            seen = 1
            n = split($0, w, /[ \t]+/)
            m = split(ENVIRON["FPL_EDITS"], ed, " ")
            for (i = 1; i <= m; i++) {
                op = substr(ed[i], 1, 1); word = substr(ed[i], 2)
                key = word; p = index(word, "="); if (p) key = substr(word, 1, p)
                for (j = 1; j <= n; j++) {
                    if (w[j] == word) w[j] = ""
                    else if (op == "+" && p && index(w[j], key) == 1) w[j] = ""
                }
                if (op == "+") w[++n] = word
            }
            out = ""
            for (j = 1; j <= n; j++) if (w[j] != "") out = out (out == "" ? "" : " ") w[j]
            print out
        }
        # Nothing to edit: fail, so that no empty command line is written.
        END { exit !seen }
    '
}

# ini_set <section> <key> <value>: sets one key. A commented-out default of the
# same key is replaced in place; a missing key or section is added.
ini_set() {
    awk -v sec="[$1]" -v key="$2" -v val="$3" '
        function emit() { if (!done) { print key "=" val; done = 1 } }
        { sub(/\r$/, "") }
        /^\[/ { if (inside) emit(); inside = ($0 == sec); if (inside) seen = 1; print; next }
        inside {
            line = $0; sub(/^[#; \t]+/, "", line)
            p = index(line, "=")
            if (p) {
                k = substr(line, 1, p - 1); sub(/[ \t]+$/, "", k)
                if (k == key) {
                    if (!done) emit()
                    else if ($0 ~ /^[#;]/) print
                    next
                }
            }
        }
        { print }
        END { if (!seen) print sec; emit() }
    '
}

# toml_get <section> <key>: a plain scalar out of carlink.toml, unquoted.
# Enough for the few keys the installer has to look at.
toml_get() {
    awk -v sec="[$1]" -v key="$2" '
        { sub(/\r$/, "") }
        /^[ \t]*\[/ { s = $0; sub(/#.*/, "", s); gsub(/[ \t]/, "", s); inside = (s == sec); next }
        inside {
            p = index($0, "="); if (!p) next
            k = substr($0, 1, p - 1); gsub(/[ \t]/, "", k)
            if (k != key) next
            v = substr($0, p + 1); sub(/^[ \t]+/, "", v)
            if (v ~ /^"/) { v = substr(v, 2); sub(/".*/, "", v) }
            else { sub(/[ \t]*(#.*)?$/, "", v) }
            print v; exit
        }
    '
}
