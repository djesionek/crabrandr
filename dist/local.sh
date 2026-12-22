#!/bin/sh
# Installs crabrandr from this clone for the user who runs it, and removes it again.
# Never run it with sudo. See "Installing" and "Uninstalling" in README.md.
#
#   dist/local.sh install [--i3] [--dry-run]
#   dist/local.sh uninstall [--purge] [--dry-run]
#
# A file is replaced or removed only if it is still what this script or the clone put there.
# The checksums of what was installed are kept in $XDG_DATA_HOME/crabrandr-local/installed.

set -eu

usage() {
    cat <<'EOF'
usage: dist/local.sh install [--i3] [--dry-run]
       dist/local.sh uninstall [--purge] [--dry-run]
  --i3       also start the daemon from the i3 config
  --purge    also remove profiles, config and state, after a question
  --dry-run  show what would happen and change nothing
EOF
}

die() {
    printf 'local.sh: %s\n' "$*" >&2
    exit 1
}

say() {
    printf '%s\n' "$*"
}

# Says what is about to happen, or in a dry run what would happen.
step() {
    if [ "$dry" = 1 ]; then
        say "would $*"
    else
        say "$*"
    fi
}

command=
dry=0
i3=0
purge=0
for arg in "$@"; do
    case $arg in
    install | uninstall)
        [ -z "$command" ] || die "one command at a time"
        command=$arg
        ;;
    --dry-run) dry=1 ;;
    --i3) i3=1 ;;
    --purge) purge=1 ;;
    -h | --help)
        usage
        exit 0
        ;;
    *)
        usage >&2
        exit 2
        ;;
    esac
done
if [ -z "$command" ]; then
    usage >&2
    exit 2
fi
[ "$command" = install ] || [ "$i3" = 0 ] || die "--i3 belongs to install"
[ "$command" = uninstall ] || [ "$purge" = 0 ] || die "--purge belongs to uninstall"

[ "$(id -u)" != 0 ] || die "this installs for your own account: do not run it with sudo"

# Every path below is built on these, so none of them may be empty or relative.
case ${HOME:-} in
/*) ;;
*) die "HOME must be set to an absolute path" ;;
esac

# $1 if it is an absolute path, else $2 (the XDG rule, which the daemon follows too).
absolute_or() {
    case $1 in
    /*) printf '%s\n' "${1%/}" ;;
    *) printf '%s\n' "$2" ;;
    esac
}

config_home=$(absolute_or "${XDG_CONFIG_HOME:-}" "${HOME%/}/.config")
data_home=$(absolute_or "${XDG_DATA_HOME:-}" "${HOME%/}/.local/share")
state_home=$(absolute_or "${XDG_STATE_HOME:-}" "${HOME%/}/.local/state")
if [ -n "${CARGO_INSTALL_ROOT:-}" ]; then
    root=$CARGO_INSTALL_ROOT
elif [ -n "${CARGO_HOME:-}" ]; then
    root=$CARGO_HOME
else
    root=${HOME%/}/.cargo
fi

nl='
'
tab=$(printf '\t')
for path in "$HOME" "$config_home" "$data_home" "$state_home" "$root"; do
    case $path in
    *"$nl"* | *"$tab"*) die "a directory name holds a tab or a line break" ;;
    esac
done
case $root in
/*) root=${root%/} ;;
*) die "CARGO_INSTALL_ROOT and CARGO_HOME must be absolute paths" ;;
esac

src=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
unit_name=crabrandr.service
unit=$config_home/systemd/user/$unit_name
desktop=$data_home/applications/crabrandr.desktop
man_dir=$data_home/man/man1
icon_dir=$data_home/icons/hicolor
# The icon files: the one in the clone, then its place in the hicolor theme.
icons="logo.svg:scalable/apps/crabrandr.svg
16x16.png:16x16/apps/crabrandr.png
24x24.png:24x24/apps/crabrandr.png
32x32.png:32x32/apps/crabrandr.png"
record_dir=$data_home/crabrandr-local
record=$record_dir/installed

block_start='# >>> crabrandr >>> added by dist/local.sh'
block_line='exec --no-startup-id systemctl --user import-environment DISPLAY XAUTHORITY && systemctl --user start crabrandr.service'
block_end='# <<< crabrandr <<<'

work=
backup=
restore=0

cleanup() {
    status=$?
    if [ "$restore" = 1 ]; then
        restore_programs
        say "the programs installed before are back" >&2
    fi
    [ -z "$backup" ] || rm -rf -- "$backup"
    [ -z "$work" ] || rm -rf -- "$work"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

work=$(mktemp -d) || die "cannot make a temporary directory"

# --- the record of what was installed: lines of kind, value, path ---------------------------

recorded() { # kind path: prints the value
    [ -f "$record" ] || return 0
    KIND=$1 KEY=$2 awk -F '\t' '$1 == ENVIRON["KIND"] && $3 == ENVIRON["KEY"] { print $2 }' "$record"
}

forget() { # kind path
    [ -f "$record" ] || return 0
    KIND=$1 KEY=$2 awk -F '\t' '!($1 == ENVIRON["KIND"] && $3 == ENVIRON["KEY"])' \
        "$record" >"$work/record"
    cat "$work/record" >"$record"
}

remember() { # kind value path
    forget "$1" "$3"
    printf '%s\t%s\t%s\n' "$1" "$2" "$3" >>"$record"
}

sum() {
    cksum <"$1"
}

# Makes a directory and records each level that was missing, to remove it again.
make_dir() {
    missing=
    level=$1
    while [ ! -d "$level" ]; do
        missing=$level$nl$missing
        level=$(dirname -- "$level")
    done
    mkdir -p -- "$1"
    mkdir -p -- "$record_dir"
    printf '%s' "$missing" | while IFS= read -r level; do
        remember dir - "$level"
    done
}

# --- files ----------------------------------------------------------------------------------

# Whether the file is what was installed: the recorded checksum, or one of the given copies.
untouched() { # file [copy...]
    file=$1
    shift
    if [ -L "$file" ] || [ ! -f "$file" ]; then
        return 1
    fi
    [ "$(recorded file "$file")" != "$(sum "$file")" ] || return 0
    for copy in "$@"; do
        if cmp -s -- "$copy" "$file"; then
            return 0
        fi
    done
    return 1
}

# Puts $1 at $2, unless what is there was made or changed by the user. Further arguments are
# other contents that count as unchanged.
put() {
    new=$1
    dest=$2
    shift 2
    if [ -L "$dest" ] || { [ -e "$dest" ] && [ ! -f "$dest" ]; }; then
        say "kept $dest: it is a link or not a regular file, so it is yours"
        return 0
    fi
    if [ -f "$dest" ]; then
        if cmp -s -- "$new" "$dest"; then
            [ "$dry" = 1 ] || { make_dir "$record_dir" && remember file "$(sum "$dest")" "$dest"; }
            return 0
        fi
        if ! untouched "$dest" "$@"; then
            say "kept $dest: it differs from what was installed (move it away and run install again to replace it)"
            return 0
        fi
    fi
    step "write $dest"
    [ "$dry" = 0 ] || return 0
    make_dir "$(dirname -- "$dest")"
    cp -- "$new" "$dest"
    remember file "$(sum "$dest")" "$dest"
}

# Removes $1 if it is unchanged; further arguments are contents that count as unchanged.
take() {
    dest=$1
    if [ ! -e "$dest" ] && [ ! -L "$dest" ]; then
        return 0
    fi
    if ! untouched "$@"; then
        say "kept $dest: it is not what was installed"
        return 0
    fi
    step "remove $dest"
    [ "$dry" = 1 ] || rm -f -- "$dest"
}

# The unit as shipped, with the path of the program in place of /usr/bin/crabrandr.
unit_with() { # ExecStart value
    EXEC=$1 awk '$0 == "ExecStart=/usr/bin/crabrandr daemon" { print "ExecStart=" ENVIRON["EXEC"] " daemon"; next } { print }' \
        "$src/dist/systemd/$unit_name"
}

# Writes the unit for this install to $work/unit, and the copies a user may have made by
# following the README to $work/unit.shipped and $work/unit.home.
make_units() {
    program=$root/bin/crabrandr
    case $program in
    *\"* | *\'* | *\\* | *\$* | *\;*)
        die "cannot write $program into a systemd unit: it holds a quote, backslash, \$ or ;"
        ;;
    esac
    program=$(printf '%s\n' "$program" | sed 's/%/%%/g')
    case $program in
    *' '*) program=\"$program\" ;;
    esac
    unit_with "$program" >"$work/unit"
    cp -- "$src/dist/systemd/$unit_name" "$work/unit.shipped"
    unit_with '%h/.cargo/bin/crabrandr' >"$work/unit.home"
}

# --- the menu entry -------------------------------------------------------------------------

# A value of type string as the Desktop Entry specification writes it: backslashes doubled.
desktop_string() {
    printf '%s\n' "$1" | sed 's/\\/\\\\/g'
}

# The path $1 as the program of an Exec key: % doubled; quoted, with " ` $ and \ escaped, if
# it holds more than plain characters; then escaped as every string value is.
desktop_exec() {
    argument=$(printf '%s\n' "$1" | sed 's/%/%%/g')
    case $1 in
    *[!A-Za-z0-9/._+,:@%-]*)
        argument=\"$(printf '%s\n' "$argument" | sed 's/["`$\\]/\\&/g')\"
        ;;
    esac
    desktop_string "$argument"
}

# Writes the desktop file for this install to $work/desktop: the shipped one with the full
# path of the editor. The name of a program in Exec may not hold a =, so then it is as shipped.
make_desktop() {
    program=$root/bin/crabrandr-gui
    case $program in
    *=*) cp -- "$src/dist/desktop/crabrandr.desktop" "$work/desktop" ;;
    *)
        EXEC=$(desktop_exec "$program") TRY=$(desktop_string "$program") awk '
            $0 == "Exec=crabrandr-gui" { print "Exec=" ENVIRON["EXEC"]; next }
            $0 == "TryExec=crabrandr-gui" { print "TryExec=" ENVIRON["TRY"]; next }
            { print }' "$src/dist/desktop/crabrandr.desktop" >"$work/desktop"
        ;;
    esac
}

# Says what dmenu_run and rofi -show run do with crabrandr-gui: they list the programs on PATH
# and read no desktop files. Only the PATH of this shell can be seen here.
path_advice() {
    program=$root/bin/crabrandr-gui
    on_path=0
    case $root in
    *:*) ;; # PATH is split at a :, so this directory cannot be on it.
    *)
        case :${PATH:-}: in
        *:"$root/bin":* | *:"$root/bin/":*) on_path=1 ;;
        esac
        ;;
    esac
    found=$(command -v crabrandr-gui 2>/dev/null || true)
    if [ -n "$found" ]; then
        # The same file by another name, such as a link to it.
        # shellcheck disable=SC3013 # -ef is in dash, bash and busybox.
        [ ! "$found" -ef "$program" ] || return 0
        # A dry run before the first install: what will be found then cannot be told.
        [ "$on_path" = 0 ] || [ -e "$program" ] || return 0
        say "dmenu_run and rofi -show run start $found, not $program."
        return 0
    fi
    [ "$on_path" = 0 ] || return 0
    case $root in
    *:*)
        say "$root/bin holds a :, so it cannot be put on PATH, and dmenu_run and rofi -show run"
        say "do not list crabrandr-gui there."
        return 0
        ;;
    esac
    say "$root/bin is not on PATH, so dmenu_run and rofi -show run do not list crabrandr-gui there."
    say "To get it listed, add that directory to PATH for the whole session, before i3 starts"
    say "(in a file your login reads), not only in the shell's rc file."
}

# --- systemd --------------------------------------------------------------------------------

have() {
    command -v "$1" >/dev/null 2>&1
}

unit_is_running() {
    have systemctl || return 1
    case $(systemctl --user is-active "$unit_name" 2>/dev/null || true) in
    active | activating | reloading | deactivating) return 0 ;;
    *) return 1 ;;
    esac
}

reload_units() {
    have systemctl || return 0
    step "reload the systemd user manager"
    [ "$dry" = 1 ] || systemctl --user daemon-reload ||
        say "systemctl --user daemon-reload failed; run it yourself"
}

# --- the i3 config --------------------------------------------------------------------------

i3_xdg=$config_home/i3/config
i3_old=${HOME%/}/.i3/config

# The config i3 reads: the XDG one if it is there, else ~/.i3/config. Empty if neither.
i3_config() {
    if [ -e "$i3_xdg" ]; then
        printf '%s\n' "$i3_xdg"
    elif [ -e "$i3_old" ]; then
        printf '%s\n' "$i3_old"
    fi
}

# Sets `markers` to none, ok or broken, and block_from and block_to to the marker lines.
find_block() {
    markers=$(START=$block_start END=$block_end awk '
        $0 == ENVIRON["START"] { starts++; from = NR }
        $0 == ENVIRON["END"] { ends++; to = NR }
        END {
            if (!starts && !ends) print "none 0 0"
            else if (starts == 1 && ends == 1 && from < to) print "ok", from, to
            else print "broken 0 0"
        }' "$1")
    block_to=${markers##* }
    markers=${markers% *}
    block_from=${markers##* }
    markers=${markers% *}
}

# Whether the block holds what this script writes and nothing else.
block_is_ours() {
    [ "$((block_to - block_from))" = 2 ] &&
        [ "$(sed -n "$((block_from + 1))p" "$1")" = "$block_line" ]
}

# Whether a line outside the block starts the daemon.
starts_outside_block() {
    START=$block_start END=$block_end awk '
        $0 == ENVIRON["START"] { inside = 1; next }
        $0 == ENVIRON["END"] { inside = 0; next }
        inside { next }
        /\\$/ { joined = joined substr($0, 1, length($0) - 1); next }
        {
            line = joined $0
            joined = ""
            if (line !~ /^[ \t]*exec(_always)?[ \t]/) next
            if (line ~ /crabrandr["\047\\]*[ \t]+["\047\\]*daemon/ ||
                line ~ /crabrandr\.service/ ||
                line ~ /systemctl.*[ \t](re)?start[ \t].*crabrandr([ \t"\047;&|]|$)/) found = 1
        }
        END { exit !found }' "$1"
}

# Copies the config beside itself, under a name that is not taken.
copy_config() {
    copy=$1.crabrandr-backup
    n=1
    while [ -e "$copy" ] || [ -L "$copy" ]; do
        copy=$1.crabrandr-backup.$n
        n=$((n + 1))
    done
    cp -- "$1" "$copy"
    say "copied $1 to $copy"
}

print_lines() {
    say "To start the daemon with i3, add this to the i3 config:"
    say "    $block_line"
}

add_block() {
    cfg=$(i3_config)
    if [ -z "$cfg" ]; then
        say "no i3 config at $i3_xdg or $i3_old: none is created, as it would replace i3's defaults"
        print_lines
        return 0
    fi
    if [ ! -f "$cfg" ] || [ ! -r "$cfg" ]; then
        say "left $cfg alone: not a readable regular file"
        print_lines
        return 0
    fi
    find_block "$cfg"
    if [ "$markers" = broken ]; then
        say "left $cfg alone: its crabrandr marker lines are incomplete or repeated"
        print_lines
    elif starts_outside_block "$cfg"; then
        say "left $cfg alone: it already starts crabrandr"
    elif [ "$markers" = ok ]; then
        if block_is_ours "$cfg"; then
            say "$cfg has the autostart already"
        else
            say "left $cfg alone: the crabrandr block in it was changed"
        fi
    elif [ ! -w "$cfg" ]; then
        say "left $cfg alone: it is read-only"
        print_lines
    elif [ -n "$(tail -n 1 "$cfg" | sed -n '/\\$/p')" ]; then
        say "left $cfg alone: its last line ends with a backslash"
        print_lines
    else
        step "add the crabrandr autostart block to $cfg"
        [ "$dry" = 0 ] || return 0
        copy_config "$cfg"
        make_dir "$record_dir"
        forget i3nl "$cfg"
        if [ -s "$cfg" ] && [ -n "$(tail -c 1 "$cfg")" ]; then
            printf '\n' >>"$cfg"
            remember i3nl - "$cfg"
        fi
        # Appending writes through a symlink and keeps the file's mode.
        printf '%s\n%s\n%s\n' "$block_start" "$block_line" "$block_end" >>"$cfg"
        say "i3 runs it at the next login"
    fi
}

remove_block() { # config
    cfg=$1
    [ -f "$cfg" ] || return 0
    find_block "$cfg"
    if [ "$markers" = broken ]; then
        say "left $cfg alone: its crabrandr marker lines are incomplete or repeated"
    elif [ "$markers" = ok ]; then
        if ! block_is_ours "$cfg"; then
            say "left $cfg alone: the crabrandr block in it was changed; remove it yourself"
        elif [ ! -w "$cfg" ]; then
            say "left $cfg alone: it is read-only; remove the crabrandr block yourself"
        else
            step "remove the crabrandr autostart block from $cfg"
            if [ "$dry" = 0 ]; then
                copy_config "$cfg"
                : >"$work/config"
                [ "$block_from" = 1 ] || sed -n "1,$((block_from - 1))p" "$cfg" >"$work/config"
                tail -n "+$((block_to + 1))" "$cfg" >"$work/after"
                # Take back the line break that was added before the block.
                if [ ! -s "$work/after" ] && [ -s "$work/config" ] &&
                    [ -n "$(recorded i3nl "$cfg")" ]; then
                    size=$(($(wc -c <"$work/config") - 1))
                    dd if="$work/config" of="$work/cut" bs=1 count="$size" 2>/dev/null
                    cat "$work/cut" >"$work/config"
                fi
                cat "$work/after" >>"$work/config"
                # Writing into the file keeps a symlink a symlink.
                cat "$work/config" >"$cfg"
            fi
        fi
    fi
    if starts_outside_block "$cfg"; then
        say "$cfg still starts crabrandr in a line of your own"
    fi
}

# Prints the lines of an i3 config that set up monitors, as "run", and its include lines, as
# "include": kind, a tab, then file:line: text. i3 reads it the same way: `set` variables are
# replaced, a line ending in a backslash goes on in the next one, a comment line does not.
# A command is looked at where the shell would find a program, so a mere mention of xrandr
# does not count. Only reads.
monitor_lines() { # config
    FILE=$1 LC_ALL=C awk '
        # Whether the words of one simple command run a program that sets up monitors.
        function runs(argv, n,    i, word, base, shell) {
            for (i = 1; i <= n; i++) {
                word = argv[i]
                if (word ~ /^[A-Za-z_][A-Za-z_0-9]*=/) continue
                if (word ~ /^-/) {
                    if (shell && word ~ /^-[a-z]*c[a-z]*$/) return i < n && line_runs(argv[i + 1])
                    continue
                }
                if (word ~ /^[0-9]+[.0-9]*[smhd]?$/) continue
                base = word
                sub(/.*\//, "", base)
                if (base ~ /^(sh|bash|dash|zsh)$/) { shell = 1; continue }
                if (base ~ /^([.!{]|source|exec|env|nohup|setsid|nice|ionice|timeout|time|command|if|then|elif|else|while|do)$/)
                    continue
                return base == "xrandr" || base == "autorandr" || word ~ /(^|\/)\.screenlayout\/./
            }
            return 0
        }
        # Whether a shell command line runs one.
        function line_runs(text,    i, c, quote, word, open, n, argv) {
            for (i = 1; i <= length(text); i++) {
                c = substr(text, i, 1)
                if (quote != "") {
                    if (c == quote) quote = ""
                    else if (quote == "\"" && c == "\\" && substr(text, i + 1, 1) ~ /["\\$`]/)
                        word = word substr(text, ++i, 1)
                    else word = word c
                } else if (c == "\"" || c == "\047") { quote = c; open = 1 }
                else if (c == "\\") { word = word substr(text, ++i, 1); open = 1 }
                else if (c ~ /[ \t;&|()`]/) {
                    if (open) argv[++n] = word
                    word = ""
                    open = 0
                    if (c !~ /[ \t]/) {
                        if (runs(argv, n)) return 1
                        n = 0
                    }
                } else if (c == "#" && !open) break
                else { word = word c; open = 1 }
            }
            if (open) argv[++n] = word
            return runs(argv, n)
        }
        # A command that i3 reads as one quoted string, without the quotes.
        function unquoted(text,    i, c, out) {
            if (text !~ /^"/) return text
            for (i = 2; i <= length(text); i++) {
                c = substr(text, i, 1)
                if (c == "\\" && substr(text, i + 1, 1) ~ /["\\]/) c = substr(text, ++i, 1)
                else if (c == "\"") return substr(text, i + 1) ~ /^[ \t]*$/ ? out : text
                out = out c
            }
            return text
        }
        # The text with the variables replaced, the longest name that fits first.
        function expanded(text,    out, name, best) {
            out = ""
            while (text != "") {
                best = ""
                if (substr(text, 1, 1) == "$")
                    for (name in value)
                        if (length(name) > length(best) &&
                            tolower(substr(text, 1, length(name))) == name) best = name
                if (best == "") {
                    out = out substr(text, 1, 1)
                    text = substr(text, 2)
                } else {
                    out = out value[best]
                    text = substr(text, length(best) + 1)
                }
            }
            return out
        }
        function add(text) {
            lines[++count] = text
            number[count] = first
            if (tolower(text) ~ /^[ \t]*set[ \t]+\$/) {
                sub(/^[ \t]*[^ \t]+[ \t]+/, "", text)
                if (match(text, /[ \t]+/))
                    value[tolower(substr(text, 1, RSTART - 1))] = unquoted(substr(text, RSTART + RLENGTH))
            }
        }
        {
            sub(/\r$/, "")
            if (!joining) {
                first = NR
                if ($0 ~ /^[ \t]*#/) next
            }
            joining = /\\$/
            if (joining) joined = joined substr($0, 1, length($0) - 1)
            else { add(joined $0); joined = "" }
        }
        END {
            if (joining) add(joined)
            for (i = 1; i <= count; i++) {
                text = lines[i]
                sub(/^[ \t]+/, "", text)
                at = ENVIRON["FILE"] ":" number[i] ": " text
                if (tolower(text) ~ /^include[ \t]/) print "include\t" at
                if (tolower(text) !~ /^exec(_always)?[ \t]/) continue
                command = expanded(text)
                sub(/^[^ \t]+[ \t]+/, "", command)
                if (tolower(command) ~ /^--no-startup-id[ \t]/) sub(/^[^ \t]+[ \t]+/, "", command)
                if (line_runs(unquoted(command))) print "run\t" at
            }
        }' <"$1"
}

# Says which lines of the i3 config may undo what crabrandr sets up: not every command that
# runs xrandr sets something, so what they do is put as a condition. Changes none of them.
warn_monitor_lines() {
    cfg=$(i3_config)
    [ -n "$cfg" ] || return 0
    if [ ! -f "$cfg" ] || [ ! -r "$cfg" ]; then
        say "did not check $cfg for lines that set up monitors: it cannot be read"
        return 0
    fi
    monitor_lines "$cfg" >"$work/monitors"
    if [ -n "$(sed -n '/^run/p' "$work/monitors")" ]; then
        say "These lines of the i3 config run xrandr, autorandr or a screen layout script:"
        sed -n 's/^run./    /p' "$work/monitors"
        say "i3 runs them by itself (exec_always again on every reload). Those that set up" \
            "outputs then undo the layout or primary output set in crabrandr, and with auto_save" \
            "the daemon saves theirs as the profile; remove or comment out those."
    fi
    if [ -n "$(sed -n '/^include/p' "$work/monitors")" ]; then
        say "Not checked for such lines: the files that these lines include."
        sed -n 's/^include./    /p' "$work/monitors"
    fi
}

# --- the programs ---------------------------------------------------------------------------

program_files="bin/crabrandr bin/crabrandr-gui .crates.toml .crates2.json"

save_programs() {
    [ -d "$root" ] || mkdir -p -- "$root"
    backup=$(mktemp -d "$root/.crabrandr-backup.XXXXXX")
    mkdir "$backup/bin"
    for file in $program_files; do
        if [ -e "$root/$file" ] || [ -L "$root/$file" ]; then
            cp -pP -- "$root/$file" "$backup/$file"
        fi
    done
    restore=1
}

restore_programs() {
    for file in $program_files; do
        if [ -e "$backup/$file" ] || [ -L "$backup/$file" ]; then
            mv -f -- "$backup/$file" "$root/$file"
        else
            rm -f -- "$root/$file"
        fi
    done
}

install_programs() {
    for package in crabrandr crabrandr-gui; do
        step "run cargo install --locked for $package into $root/bin"
    done
    [ "$dry" = 0 ] || return 0
    have cargo || die "cargo is not on PATH"
    save_programs
    for package in crabrandr crabrandr-gui; do
        cargo install --locked --root "$root" --path "$src/crates/$package" ||
            die "installing $package failed; nothing else was changed"
    done
    restore=0
}

remove_programs() {
    for package in crabrandr crabrandr-gui; do
        program=$root/bin/$package
        [ -e "$program" ] || continue
        step "remove $program with cargo uninstall"
        [ "$dry" = 0 ] || continue
        if ! have cargo || ! cargo uninstall --root "$root" "$package" </dev/null; then
            say "kept $program: cargo could not uninstall it"
            printf '%s\n' "$root" >>"$work/kept_roots"
        fi
    done
}

# --- the commands ---------------------------------------------------------------------------

do_install() {
    # A missing icon stops the install before anything is built or written.
    for icon in $icons; do
        [ -f "$src/crates/crabrandr-gui/icons/${icon%%:*}" ] ||
            die "crates/crabrandr-gui/icons/${icon%%:*} is missing from the clone"
    done
    make_units
    make_desktop
    install_programs

    if [ "$dry" = 0 ]; then
        make_dir "$record_dir"
        remember root - "$root"
    fi
    for page in "$src"/dist/man/*.1; do
        put "$page" "$man_dir/${page##*/}"
    done
    # Pages of an earlier version that this one no longer has.
    if [ -f "$record" ]; then
        awk -F '\t' '$1 == "file" { print $3 }' "$record" >"$work/installed"
        while IFS= read -r file; do
            case $file in
            "$man_dir"/crabrandr*.1)
                [ -e "$src/dist/man/${file##*/}" ] || take "$file"
                ;;
            esac
        done <"$work/installed"
    fi
    # An unchanged entry of an earlier install, which ran the editor by name, is replaced.
    put "$work/desktop" "$desktop" "$src/dist/desktop/crabrandr.desktop"
    if cmp -s -- "$work/desktop" "$src/dist/desktop/crabrandr.desktop"; then
        say "a desktop file cannot hold a path with a =, so the entry this script writes runs" \
            "crabrandr-gui by name and needs $root/bin on the launcher's PATH"
    fi
    for icon in $icons; do
        put "$src/crates/crabrandr-gui/icons/${icon%%:*}" "$icon_dir/${icon#*:}"
    done
    put "$work/unit" "$unit" "$work/unit.shipped" "$work/unit.home"
    reload_units
    if [ -e "$unit" ] && unit_is_running; then
        step "restart the running daemon"
        [ "$dry" = 1 ] || systemctl --user try-restart "$unit_name" ||
            say "the daemon did not restart: see systemctl --user status crabrandr"
    fi

    if [ "$i3" = 1 ]; then
        add_block
    else
        print_lines
    fi
    path_advice
    warn_monitor_lines
}

do_uninstall() {
    config_dir=$config_home/crabrandr
    state_dir=$state_home/crabrandr
    remove_data=0
    if [ "$purge" = 1 ]; then
        if [ "$dry" = 1 ]; then
            remove_data=1
        else
            printf 'Remove the profiles, config and state in %s and %s? [y/N] ' \
                "$config_dir" "$state_dir"
            answer=
            read -r answer || true
            case $answer in
            y | Y | yes) remove_data=1 ;;
            *) say "keeping them" ;;
            esac
        fi
    fi

    # Every root that install built into, the latest last; without a record, the one the
    # environment names.
    : >"$work/roots"
    [ ! -f "$record" ] ||
        awk -F '\t' '$1 == "root" && $3 ~ /^\// { print $3 }' "$record" >"$work/roots"
    if [ -s "$work/roots" ]; then
        root=$(tail -n 1 "$work/roots")
    else
        printf '%s\n' "$root" >"$work/roots"
    fi
    make_units
    make_desktop

    # The daemon first: it takes back a trial that runs before it ends. A unit of a package
    # elsewhere is not ours to stop.
    if [ -e "$unit" ] && unit_is_running; then
        step "stop the daemon"
        [ "$dry" = 1 ] || systemctl --user stop "$unit_name" ||
            die "the daemon did not stop; nothing was removed"
    fi
    if untouched "$unit" "$work/unit" "$work/unit.shipped" "$work/unit.home" && have systemctl &&
        [ "$(systemctl --user is-enabled "$unit_name" 2>/dev/null || true)" = enabled ]; then
        step "disable $unit_name"
        [ "$dry" = 1 ] || systemctl --user disable "$unit_name" ||
            say "systemctl --user disable failed"
    fi

    remove_block "$i3_xdg"
    [ "$i3_old" -ef "$i3_xdg" ] || remove_block "$i3_old"

    if [ -e "$unit" ] || [ -L "$unit" ]; then
        take "$unit" "$work/unit" "$work/unit.shipped" "$work/unit.home"
        reload_units
    fi
    take "$desktop" "$work/desktop" "$src/dist/desktop/crabrandr.desktop"
    for icon in $icons; do
        take "$icon_dir/${icon#*:}" "$src/crates/crabrandr-gui/icons/${icon%%:*}"
    done
    for page in "$src"/dist/man/*.1; do
        take "$man_dir/${page##*/}" "$page"
    done
    if [ -f "$record" ]; then
        awk -F '\t' '$1 == "file" { print $3 }' "$record" >"$work/installed"
        while IFS= read -r file; do
            case $file in
            "$man_dir"/crabrandr*.1)
                [ -e "$src/dist/man/${file##*/}" ] || take "$file"
                ;;
            esac
        done <"$work/installed"
    fi
    : >"$work/kept_roots"
    while IFS= read -r root; do
        remove_programs
    done <"$work/roots"

    if [ "$dry" = 0 ] && [ -f "$record" ]; then
        # Deepest last in the record, so from the end; only empty directories go.
        awk -F '\t' '$1 == "dir" { dirs[++n] = $3 } END { while (n) print dirs[n--] }' \
            "$record" >"$work/dirs"
        awk -F '\t' '$1 == "dir" { print $3 }' "$record" >"$work/dirs_down"
        rm -f -- "$record"
        # A root that still holds a program stays recorded, for the next uninstall.
        while IFS= read -r kept; do
            remember root - "$kept"
        done <"$work/kept_roots"
        while IFS= read -r dir; do
            rmdir -- "$dir" 2>/dev/null || true
        done <"$work/dirs"
        if [ -s "$work/kept_roots" ]; then
            while IFS= read -r dir; do
                [ ! -d "$dir" ] || remember dir - "$dir"
            done <"$work/dirs_down"
            say "run uninstall again to remove what cargo kept"
        fi
    fi

    for dir in "$config_dir" "$state_dir"; do
        [ -e "$dir" ] || [ -L "$dir" ] || continue
        if [ "$remove_data" = 0 ]; then
            say "kept your files in $dir"
        elif [ -L "$dir" ]; then
            say "kept $dir: it is a link; remove it and what it points to yourself"
        else
            step "remove $dir"
            [ "$dry" = 1 ] || rm -rf -- "$dir"
        fi
    done

    if [ -n "${XDG_RUNTIME_DIR:-}" ] && [ -e "$XDG_RUNTIME_DIR/crabrandr.sock" ] && [ "$dry" = 0 ]; then
        # pkill would also end the daemon of a unit that is not ours, a package's.
        if unit_is_running; then
            say "$unit_name is still active and was not installed by this script: its daemon was left running"
        else
            say "a daemon that was not started through the unit may still run: stop it with pkill -x crabrandr"
        fi
    fi
}

"do_$command"
