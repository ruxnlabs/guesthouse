#!/bin/sh
# Runs one step of a recipe in an Ubuntu guest, as root. The host copies this and the job into
# /var/lib/guesthouse-recipe and runs it with a word: "ready", "prepare", "run" and a step's number, or
# "stop". After "prepare" and "run NUMBER" can come how many seconds apart the signs of life are.
#
# "prepare" and a step run in a session of their own, and what they say goes to a file. While they do
# anything, a line that starts with GUESTHOUSE_RECIPE_ALIVE goes out now and then, and the end of what
# they said comes last. One that does nothing is silent, and the host ends it with "stop".
#
# All that a step starts is looked for each second and written down, each by its number and when it began,
# so that one that went into a session of its own, dropped its environment and lost its parent is still
# known. One that did all of that before it was ever looked for is not.
#
# The job is data. A line of it is only ever read into variables: a package name is one argument after
# "--", and a script comes in as Base64 and is decoded into a file of its own, which bash runs.
set -eu
# Each of the first three can be set by a test, which has no guest.
folder=${GUESTHOUSE_RECIPE_FOLDER:-/var/lib/guesthouse-recipe}
marker=${GUESTHOUSE_FIRST_BOOT_MARKER:-/var/lib/nvfwd/first-boot-done}
update_pause=${GUESTHOUSE_UPDATE_PAUSE:-10}
job=$folder/job
# How long apt waits for another program that holds its lock, such as an upgrade.
lock_seconds=1800
update_tries=30
alive_word=GUESTHOUSE_RECIPE_ALIVE
# As much of the end of what a step said as the host keeps, and how much more than that can take room on
# the guest's disk before it is let go.
said_most=8192
said_spare=1048576
# How much of it is too much to wait any longer for the step to pause while its end is copied.
said_too_much=67108864
# How often the processes of a step are looked for.
look_seconds=1
# How long a step has to end by itself, and then after it is killed, in half seconds.
stop_rounds=20
kill_rounds=10
newline='
'
export DEBIAN_FRONTEND=noninteractive

# The note of the step that runs, and of one that is being stopped: its first process, when that began,
# the boot it is of, and a word that every process it starts has in its environment. All it started that
# was seen is in the file seen.WORD, a line "NUMBER:BEGAN" each.
use_folder() {
    folder=$1
    running=$folder/running
    stopping=$folder/stopping
}
use_folder "$folder"

# The first boot installs the desktop and then restarts the guest, so it is ready when its marker is
# older than this boot and no restart is on its way. A step started before then would be cut off.
# Nor while the GPU step of this boot is waiting or running: a step that installs GPU software, such
# as CUDA, must find it done, with the GPU on or off. A guest with no GPU step has no job for it.
ready() {
    [ -f "$marker" ] || exit 1
    booted=$(($(date +%s) - $(cut -d. -f1 /proc/uptime)))
    [ "$(stat -c %Y "$marker")" -lt "$booted" ] || exit 1
    if systemctl list-jobs 2>/dev/null | grep -Eq 'reboot|shutdown|poweroff|nvfwd-gpu\.service'; then
        exit 1
    fi
}

# Another program can hold the lists for a while, so a failed update is tried again.
prepare() {
    tries=0
    until apt-get update; do
        tries=$((tries + 1))
        [ "$tries" -lt "$update_tries" ] || exit 1
        sleep "$update_pause"
    done
}

install_package() {
    case $1 in
        '' | -* | *[!a-z0-9.+-]*)
            printf '%s is not a package name.\n' "$1" >&2
            exit 2
            ;;
    esac
    apt-get install -y -o DPkg::Lock::Timeout="$lock_seconds" -- "$1"
}

run_script() {
    file=$(mktemp "$folder/script.XXXXXX")
    printf '%s' "$1" | base64 -d >"$file"
    status=0
    bash "$file" || status=$?
    rm -f "$file"
    exit "$status"
}

step() {
    case $1 in
        '' | *[!0-9]*)
            echo "A step is a number." >&2
            exit 2
            ;;
    esac
    found=
    while IFS=' ' read -r word index kind rest; do
        if [ "$word" = step ] && [ "$index" = "$1" ]; then
            found=yes
            break
        fi
    done <"$job"
    if [ -z "$found" ]; then
        echo "The job has no step $1." >&2
        exit 2
    fi
    case $kind in
        apt) install_package "$rest" ;;
        script) run_script "$rest" ;;
        *)
            echo "The job's step $1 is of a kind this has not got." >&2
            exit 2
            ;;
    esac
}

# The processes of a step on one line, "NUMBER:BEGAN" each, after the processor time they have had. $1 is
# its first process. $2 is when that began, as its number can be another program's by now, and is empty
# where it can't be. $3 is the word of the step. They are the first one, those with the word in their
# environment, those seen before, and then all that these started and all in the sessions these are in. A
# step has sessions of its own only, and the one this runs in never counts. Each new one is written down.
#
# After those come, with a "?" first, any in the session of a first process that is gone, when nothing
# known to be of the step is in it: that number can have been another program's since.
#
# Says no, and nothing else, when it could not look at all there is or at all that was written down.
processes_of() {
    marked=$(marked_with "$3") || return 1
    # Each process is read by itself, as one can end meanwhile. This one is there, or nothing was read.
    listed=$(LC_ALL=C awk -v root="$1" -v begun="$2" -v marked="$marked" -v here="$$" -v seen="$folder/seen.$3" '
        function take(pid) {
            mine[pid] = 1
            if (session[pid] != session[here] && session[pid] != 0) ours[session[pid]] = 1
        }
        function read_one(pid, file, text, field) {
            file = "/proc/" pid "/stat"
            if ((getline text < file) > 0) {
                # The name is in brackets, and can have spaces and brackets of its own.
                sub(/^.*\) /, "", text)
                if (split(text, field, " ") < 20) exit 3
                # Also those that have ended and are only there for their parent to see.
                session[pid] = field[4]
                if (field[1] == "Z" || field[1] == "X") {
                    if (pid == root && field[20] == begun) ours[root] = 1
                } else {
                    order[++count] = pid
                    parent[pid] = field[2]
                    ticks[pid] = field[12] + field[13] + field[14] + field[15]
                    began[pid] = field[20]
                }
            } else missed = missed " " pid
            close(file)
        }
        BEGIN {
            for (i = 1; i < ARGC; i++) read_one(substr(ARGV[i], 7))
            if (!(here in session)) exit 3
            words = split(marked, word)
            for (i = 1; i <= words; i++) if (word[i] in parent) take(word[i])
            while ((got = (getline line < seen)) > 0) {
                known[line] = 1
                split(line, part, ":")
                if ((part[1] in parent) && began[part[1]] == part[2]) take(part[1])
            }
            if (got < 0) exit 3
            close(seen)
            if ((root in parent) && (begun == "" || began[root] == begun)) take(root)
            do {
                more = 0
                for (i = 1; i <= count; i++) {
                    pid = order[i]
                    if (!(pid in mine) && ((parent[pid] in mine) || (session[pid] in ours))) {
                        take(pid)
                        more = 1
                    }
                }
            } while (more)
            line = ""
            for (i = 1; i <= count; i++) {
                pid = order[i]
                key = pid ":" began[pid]
                if (pid in mine) {
                    spent += ticks[pid]
                    line = line " " key
                    if (!(key in known)) {
                        print key >> seen
                        wrote = 1
                    }
                } else if (!(root in parent) && session[pid] == root) unsure = unsure " ?" key
            }
            if (wrote && close(seen) != 0) exit 3
            printf "%s\n%.0f%s%s\n", missed, spent, line, unsure
        }' /proc/[0-9]*) || return 1
    # The first line has those that could not be read. They have ended, or this did not see all there is.
    for one in ${listed%%"$newline"*}; do
        [ ! -e "/proc/$one" ] || return 1
    done
    printf '%s\n' "${listed#*"$newline"}"
}

# The numbers of the processes with the word $1 of a step in their environment, on one line. Says no when
# it could not look.
marked_with() {
    status=0
    found=$(LC_ALL=C grep -lF -- "GUESTHOUSE_RECIPE_STEP=$1" /proc/[0-9]*/environ 2>&1) || status=$?
    case $status in
        0 | 1) ;;
        2) misses_nothing "$found" || return 1 ;;
        *) return 1 ;;
    esac
    printf '%s\n' "$found" | sed -n 's|^/proc/\([0-9]*\)/environ$|\1|p' | tr '\n' ' '
}

# Whether all that grep could not read, by what it said in $1, is nothing that can be a step's: one that has
# ended, or has no memory and so no environment, as the kernel's own. One that is there and refuses may be
# the step's. Only an account that is not root meets those of others, which can't be read at all, and a
# step's is known by the other ways too.
misses_nothing() {
    missed='' refused='' folders=''
    old_ifs=$IFS
    IFS=$newline
    for line in $1; do
        one=${line%/environ*}
        one=${one##*/proc/}
        case $one in '' | *[!0-9]*) return 1 ;; esac
        case $line in
            "/proc/$one/environ") ;;
            *"/proc/$one/environ: No such file or directory" | *"/proc/$one/environ: No such process") missed=yes ;;
            *"/proc/$one/environ: Permission denied") missed=yes refused="$refused $one" folders="$folders /proc/$one" ;;
            *) return 1 ;;
        esac
    done
    IFS=$old_ifs
    [ -n "$missed" ] || return 1
    [ -n "$refused" ] || return 0
    account=$(id -u) || return 1
    # Whose each is. One that ended just now has no line.
    # shellcheck disable=SC2086 # Each is a folder of its own.
    owners=$newline$(stat -c '%u %n' $folders 2>/dev/null)$newline || :
    for one in $refused; do
        # One without memory, whose size is the 21st word after its name: it has ended and is only there for
        # its parent to see, or is just about to. Some kernels refuse it, others say that it has no environment.
        state=$(cat "/proc/$one/stat" 2>/dev/null) || state=
        # shellcheck disable=SC2086 # Each word is one of its own.
        set -- ${state##*) }
        [ "${21:-unknown}" != 0 ] || continue
        [ -d "/proc/$one" ] || continue
        [ "$account" -ne 0 ] || return 1
        case $owners in
            *"$newline$account /proc/$one$newline"*) return 1 ;;
            *" /proc/$one$newline"*) ;;
            *) return 1 ;;
        esac
    done
}

# Whether the file $1 is one of what was seen of a step, every line of it "NUMBER:BEGAN" and whole.
is_seen_file() {
    if [ ! -f "$1" ] || [ ! -r "$1" ]; then return 1; fi
    status=0
    # No line that is anything else is what 1 says. 2 is that it could not be read.
    LC_ALL=C grep -avqE '^[1-9][0-9]{0,9}:[0-9]{1,20}$' "$1" || status=$?
    [ "$status" -eq 1 ] || return 1
    # The end of the last line is all there is to its last character.
    ends=$(tail -c 1 "$1") || return 1
    [ -z "$ends" ]
}

is_boot() {
    printf '%s\n' "$1" | LC_ALL=C grep -qixE '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}'
}

# Reads the note $1 of a step into $root, $begun, $boot and $word. Says no when it is not a whole one, or
# has anything more in it.
read_note() {
    root='' begun='' boot='' word=''
    { IFS=' ' read -r root begun boot word <"$1"; } 2>/dev/null || return 1
    case $root in '' | 0* | *[!0-9]*) return 1 ;; esac
    case $begun in '' | *[!0-9]*) return 1 ;; esac
    if [ "${#root}" -gt 10 ] || [ "${#begun}" -gt 20 ]; then return 1; fi
    is_boot "$boot" || return 1
    case $word in '' | *[!0-9a-zA-Z-]*) return 1 ;; esac
    printf '%s %s %s %s\n' "$root" "$begun" "$boot" "$word" | cmp -s - "$1" || return 1
    boot=$(printf '%s' "$boot" | tr A-F a-f)
}

# Whether there is anything by the name $1.
is_there() { [ -e "$1" ] || [ -L "$1" ]; }

# Ends the steps that are noted, if any are. Says no when something of one is still there, which is then
# in $left, or when it can't tell, and then $left is "unknown" and $why says of what. The note is kept.
stop_step() {
    left='' why=''
    for note in "$stopping" "$running"; do
        is_there "$note" || continue
        if ! can_tell "$note"; then
            # Its step can have ended just now, and taken it along.
            is_there "$note" || continue
            left=unknown
            return 1
        fi
        # From here on it is this one's, and the runner of the step leaves it alone.
        if [ "$note" = "$running" ] && ! mv -f "$running" "$stopping" 2>/dev/null; then
            is_there "$running" || continue
            left=unknown why="The note of the step can't be moved: $running"
            return 1
        fi
        end_noted || return 1
    done
}

# Reads the note $1, and looks once at what of its step is there. Says no, and why in $why, when it can't.
# Nothing is changed by then but for what is newly seen.
can_tell() {
    if ! read_note "$1"; then
        why="The note of the step can't be read: $1"
        return 1
    fi
    this_boot=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null) || this_boot=
    if ! is_boot "$this_boot"; then
        why="The guest does not say which boot this is, so the note of the step can't be read: $1"
        return 1
    fi
    # Nothing outlives a boot.
    [ "$boot" = "$this_boot" ] || return 0
    look_for_rest
}

# The same as "stop_step" for the one whose note was read last. It is asked to end, and killed when it does
# not.
end_noted() {
    if [ "$boot" = "$this_boot" ]; then
        round=0
        while :; do
            # Twice, as one that starts another and ends can slip through a single look.
            if ! look_for_rest || { [ -z "$left" ] && ! look_for_rest; }; then
                left=unknown
                return 1
            fi
            [ -n "$left" ] || break
            [ "$round" -lt $((stop_rounds + kill_rounds)) ] || return 1
            if [ "$round" -eq 0 ]; then
                send TERM
            elif [ "$round" -ge "$stop_rounds" ]; then
                send KILL
            fi
            round=$((round + 1))
            sleep 0.5
        done
    fi
    # Another step's note can still be there, and nothing is known of that one without what was seen of it.
    rm -f "$stopping" "$folder/seen.$word" || return 1
    # These don't say whose they are, so they stay until no other step is noted.
    is_there "$running" || rm -f "$folder"/script.* "$folder"/said.*
}

# Puts what there is of the step in $left. Says no, and why in $why, when it can't tell.
look_for_rest() {
    seen_file=$folder/seen.$word
    tries=0
    until is_seen_file "$seen_file"; do
        # A line can be half written just now.
        tries=$((tries + 1))
        if [ "$tries" -ge 3 ]; then
            why="What was seen of the step can't be read: $seen_file"
            return 1
        fi
        sleep 0.1
    done
    if ! left=$(processes_of "$root" "$begun" "$word"); then
        why="The guest's processes can't be read."
        return 1
    fi
    case $left in
        *' '*) left=${left#* } ;;
        *) left= ;;
    esac
}

# Whether process $1 still began at $2, and is not a later one with its number.
is_still() {
    { IFS= read -r line <"/proc/$1/stat"; } 2>/dev/null || return 1
    then=$2
    # shellcheck disable=SC2086 # Each word after the name, of which the 20th is when it began.
    set -- ${line##*) }
    [ "$#" -ge 20 ] || return 1
    shift 19
    [ "$1" = "$then" ]
}

# The whole group at once first, so that nothing it starts meanwhile is missed, and then each process, as
# some have a group of their own.
send() {
    case " $left " in
        *" $root:$begun "*) if is_still "$root" "$begun"; then kill -s "$1" -- "-$root" 2>/dev/null || :; fi ;;
    esac
    for one in $left; do
        case $one in \?*) continue ;; esac
        if is_still "${one%:*}" "${one#*:}"; then kill -s "$1" -- "${one%:*}" 2>/dev/null || :; fi
    done
}

# Only the process numbers of $1.
numbers() {
    for one in $1; do
        one=${one#\?}
        printf '%s ' "${one%:*}"
    done | sed 's/ $//'
}

stop() {
    if [ -n "$1" ]; then use_folder "$1"; fi
    if [ ! -d "$folder" ]; then
        echo "STOP_FAILED There is no folder $folder."
        exit 1
    fi
    if stop_step; then
        echo STOPPED
    elif [ "$left" = unknown ]; then
        echo "STOP_FAILED $why"
        exit 1
    else
        echo "STILL_RUNNING $(numbers "$left")"
        exit 1
    fi
}

# What a step has done so far: its processes, their processor time, what they read and wrote, and how
# much it said. $1 is its first process, $2 the file with what it said and $3 its word. Says no when it
# could not look.
look() {
    ticks=$(processes_of "$1" '' "$3") || return 1
    pids=${ticks#* }
    ticks=${ticks%% *}
    files=
    for one in $pids; do files="$files /proc/${one%:*}/io"; done
    # shellcheck disable=SC2086 # Each is a file of its own.
    moved=$({ cat /dev/null $files 2>/dev/null || :; } |
        awk '/^[rw]char:/ { bytes += $2 } END { printf "%.0f", bytes }') || return 1
    size=$(stat -c %s "$2" 2>/dev/null) || size=0
    if [ "$size" -ge $((let_go + said_most + said_spare)) ]; then
        # The room of all but the end goes, and the file's size stays, which is how much was said. Where
        # that can't be done the end goes to a file of its own and then all of it goes: the step writes on
        # where it was, so the size comes back.
        if fallocate --punch-hole --offset 0 --length "$((size - said_most))" "$2" 2>/dev/null ||
            keep_end "$1" "$2" "$((size - let_go))"; then
            let_go=$((size - said_most))
        fi
    fi
}

# Copies the end of the file $2 and lets go of all of it. What the step, whose first process is $1, says after
# the copy and before the file goes is lost, and that can be the last it says. So the copy is made again when
# it said something meanwhile. Says no when it never paused, and nothing goes until a later look, unless the
# file takes $3 bytes and that is too much to wait any longer.
keep_end() {
    copies=0
    said_to "$1" "$2"
    while :; do
        copied_to=$written_to
        tail -c "$said_most" "$2" >"$2.end" 2>/dev/null || :
        said_to "$1" "$2"
        copies=$((copies + 1))
        if [ "$written_to" = "$copied_to" ]; then break; fi
        if [ "$copies" -ge 5 ]; then
            if [ "$3" -ge "$said_too_much" ]; then break; fi
            return 1
        fi
    done
    : >"$2"
}

# Puts how far the step has written in the file $2 in $written_to. Its first process $1 tells that without a
# program being started, so next to nothing can be said between this and what is done by it. One that has
# ended doesn't, and then the file's size does.
said_to() {
    written_to=
    { read -r _ written_to <"/proc/$1/fdinfo/1"; } 2>/dev/null ||
        written_to=$(stat -c %s "$2" 2>/dev/null) || :
}

# Says that the step is alive when it did anything since this last said so: said something, started or
# ended a process, or used a tenth of a second of processor time or 4 KiB of reading and writing. The
# first three are as for "look", and $4 is how many seconds apart. The clock is the time since boot, as the
# host can set the other.
watch_step() {
    beat=0
    let_go=0
    active=
    IFS='. ' read -r last _ </proc/uptime
    ticks=0 moved=0 size=0 pids=
    look "$1" "$2" "$3" || :
    # What it waits with must not hold the runner's way out open after this ends, and nor must this after
    # the runner.
    while sleep "$look_seconds" >/dev/null 2>&1 && [ -d "/proc/$$" ]; do
        ticks_before=$ticks moved_before=$moved size_before=$size pids_before=$pids
        if ! look "$1" "$2" "$3"; then
            # That says nothing of the step, so the next look is held against the one before.
            ticks=$ticks_before moved=$moved_before size=$size_before pids=$pids_before
            continue
        fi
        if [ "$size" -ne "$size_before" ] || [ "$pids" != "$pids_before" ] ||
            [ "$ticks" -ge $((ticks_before + 10)) ] || [ "$moved" -ge $((moved_before + 4096)) ]; then
            active=yes
        else
            # Little by little adds up.
            ticks=$ticks_before moved=$moved_before
        fi
        IFS='. ' read -r now _ </proc/uptime
        if [ -n "$active" ] && [ $((now - last)) -ge "$4" ]; then
            beat=$((beat + 1))
            echo "$alive_word $beat"
            last=$now
            active=
        fi
    done
}

# Runs the words after the first, the seconds between two signs of life, as a step, and ends with its
# status. An earlier step that still runs, as one whose host went away does, goes first.
as_step() {
    every=$1
    shift
    case $every in
        '' | *[!0-9]*)
            echo "The time between signs of life is a number of seconds." >&2
            exit 2
            ;;
    esac
    if ! stop_step; then
        if [ "$left" = unknown ]; then
            printf '%s\n' "An earlier step may still be running. $why" \
                "Nothing was started. Restart the guest and run the recipe again. If it says the same then," \
                "delete the file it names." >&2
        else
            echo "An earlier step is still running and could not be stopped: $(numbers "$left")" >&2
        fi
        exit 1
    fi
    word=$(cat /proc/sys/kernel/random/uuid)
    seen=$folder/seen.$word
    : >"$seen"
    said=$(mktemp "$folder/said.XXXXXX")
    # What a shell starts in the background ignores these two for good, unless they are put back.
    signals=
    if env --default-signal=INT,QUIT true 2>/dev/null; then signals=--default-signal=INT,QUIT; fi
    step='' watcher=''
    trap interrupted TERM INT HUP
    # shellcheck disable=SC2086 # No word at all where env can't.
    env $signals GUESTHOUSE_RECIPE_STEP="$word" setsid -w sh "$0" noted "$@" >"$said" 2>&1 &
    step=$!
    watch_step "$step" "$said" "$word" "$every" &
    watcher=$!
    status=0
    wait "$step" 2>/dev/null || status=$?
    end_watcher
    # Not while a "stop" is at work on it, which still needs both.
    if grep -qF -- "$word" "$running" 2>/dev/null; then rm -f "$running" "$seen"; fi
    # What was let go reads as zeros.
    { cat "$said.end" 2>/dev/null || :; tail -c "$said_most" "$said" 2>/dev/null || :; } |
        tr -d '\000' | tail -c "$said_most"
    rm -f "$said" "$said.end"
    exit "$status"
}

end_watcher() {
    if [ -n "$watcher" ]; then
        kill "$watcher" 2>/dev/null || :
        wait "$watcher" 2>/dev/null || :
    fi
}

interrupted() {
    trap '' TERM INT HUP
    end_watcher
    # It may not have written its note yet. Once it has, all it started is found before it is ended.
    if [ -n "$step" ] && [ ! -e "$running" ] && [ ! -e "$stopping" ]; then kill "$step" 2>/dev/null || :; fi
    if stop_step; then rm -f "$said" "$said.end" "$seen"; fi
    exit 143
}

# In the step's own session: writes the note, whole or not at all, before it does anything else.
noted() {
    began=$(sed 's/^.*) //' "/proc/$$/stat" | cut -d' ' -f20)
    printf '%s %s %s %s\n' "$$" "$began" "$(cat /proc/sys/kernel/random/boot_id)" \
        "$GUESTHOUSE_RECIPE_STEP" >"$running.new"
    # A guest that is cut off would otherwise find an empty one after it, which nobody can read.
    sync "$running.new" 2>/dev/null || :
    mv -f "$running.new" "$running"
    case $1 in
        prepare) prepare ;;
        run) step "${2:-}" ;;
    esac
}

case ${1:-} in
    ready) ready ;;
    prepare) as_step "${2:-60}" prepare ;;
    run) as_step "${3:-60}" run "${2:-}" ;;
    stop) stop "${2:-}" ;;
    noted)
        shift
        noted "$@"
        ;;
    *)
        echo "usage: run.sh ready | prepare [SECONDS] | run NUMBER [SECONDS] | stop [FOLDER]" >&2
        exit 2
        ;;
esac
