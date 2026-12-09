# The commands a terminal runs by name, in ~/.local/bin.

t_the_commands_run_the_current_version_by_name() {
    release 1.0
    give_everything
    install_version 1.0
    check_exit 0
    for command in guesthouse guesthouse-vm guesthouse-check; do
        check_there "$H/.local/bin/$command"
        grep -qF "$H/.local/bin/$command" "$H/.local/lib/guesthouse/manifest" || fail "the manifest lacks $command"
    done
    [ "$(sandbox "$H/.local/bin/guesthouse")" = "guesthouse 1.0" ] || fail "guesthouse didn't run 1.0"
    [ "$(sandbox "$H/.local/bin/guesthouse-vm")" = "guesthouse-vm 1.0" ] || fail "guesthouse-vm didn't run 1.0"
    cp "$H/.local/bin/guesthouse-vm" "$T/command-before"
    release 2.0
    install_version 2.0
    check_exit 0
    check_same "$T/command-before" "$H/.local/bin/guesthouse-vm" "an update rewrote the command"
    [ "$(sandbox "$H/.local/bin/guesthouse-vm")" = "guesthouse-vm 2.0" ] || fail "guesthouse-vm didn't run 2.0"
}

t_a_command_tells_the_program_where_it_is() {
    release 1.0
    give_everything
    install_version 1.0
    printf '#!/bin/sh\nprintf "%%s|%%s\\n" "$GUESTHOUSE_PROGRAM" "$*"\n' >"$H/.local/lib/guesthouse/1.0/guesthouse-vm"
    [ "$(sandbox "$H/.local/bin/guesthouse-vm" start "my machine")" = "$H/.local/lib/guesthouse/current|start my machine" ] ||
        fail "the command didn't pass the program folder and its arguments on"
}

t_with_the_folder_on_path_it_says_the_name() {
    release 1.0
    give_everything
    ALSO_ON_PATH=$H/.local/bin
    install_version 1.0
    check_exit 0
    check_said "run it in a terminal with:"
    check_said "These run by name too: guesthouse-vm guesthouse-check"
    check_not_said "isn't on your PATH"
    check_not_said "GUESTHOUSE_PROGRAM="
}

t_with_the_folder_off_path_it_says_the_whole_path_and_why() {
    release 1.0
    give_everything
    install_version 1.0
    check_exit 0
    check_said "env \"GUESTHOUSE_PROGRAM=$H/.local/lib/guesthouse/current\" \"$H/.local/lib/guesthouse/current/guesthouse\""
    check_said "$H/.local/bin isn't on your PATH. Once it is, these run by name: guesthouse guesthouse-vm guesthouse-check"
}

t_a_command_of_the_users_own_is_left_alone() {
    release 1.0
    give_everything
    mkdir -p "$H/.local/bin" "$H/elsewhere"
    printf '#!/bin/sh\necho mine\n' >"$H/.local/bin/guesthouse-vm"
    printf '#!/bin/sh\necho linked\n' >"$H/elsewhere/check"
    ln -s "$H/elsewhere/check" "$H/.local/bin/guesthouse-check"
    cp "$H/.local/bin/guesthouse-vm" "$T/mine"
    install_version 1.0
    check_exit 0
    check_said "$H/.local/bin already has its own, which I left as they are: guesthouse-vm guesthouse-check"
    check_same "$T/mine" "$H/.local/bin/guesthouse-vm" "the user's own command was written over"
    [ -L "$H/.local/bin/guesthouse-check" ] || fail "the user's own link was replaced"
    check_there "$H/.local/bin/guesthouse"
    ! grep -qF "$H/.local/bin/guesthouse-vm" "$H/.local/lib/guesthouse/manifest" || fail "the manifest lists the user's command"
    answering 'yes\n' "$SHELL_UNDER_TEST" "$H/.local/lib/guesthouse/current/uninstall.sh"
    check_exit 0
    check_gone "$H/.local/bin/guesthouse"
    check_same "$T/mine" "$H/.local/bin/guesthouse-vm" "uninstalling took the user's own command"
    check_not_said "left alone, as it changed"
}

t_a_command_changed_since_the_install_stays_through_an_update_and_an_uninstall() {
    release 1.0
    give_everything
    install_version 1.0
    printf '#!/bin/sh\necho changed\n' >"$H/.local/bin/guesthouse-vm"
    release 2.0
    install_version 2.0
    check_exit 0
    [ "$(sandbox "$H/.local/bin/guesthouse-vm")" = changed ] || fail "the update wrote over a changed command"
    answering 'yes\n' "$SHELL_UNDER_TEST" "$H/.local/lib/guesthouse/current/uninstall.sh"
    check_exit 0
    check_there "$H/.local/bin/guesthouse-vm"
    check_gone "$H/.local/bin/guesthouse"
}

t_uninstalling_takes_the_commands_and_their_folder() {
    release 1.0
    give_everything
    snapshot >"$T/before"
    install_version 1.0
    check_there "$H/.local/bin/guesthouse-vm"
    answering 'yes\n' "$SHELL_UNDER_TEST" "$H/.local/lib/guesthouse/current/uninstall.sh"
    check_exit 0
    check_home_is "$T/before"
}
