# Shell integration for bash. Reports the working directory to rio
# (OSC 7) before every prompt, which powers the title path variables
# and opening new tabs in the current directory, and marks prompts and
# commands with OSC 133 so rio can announce a long command when it
# ends.
#
# Nothing in the environment points bash at a startup file of rio's
# choosing, except in POSIX mode: rio starts it with `--posix` and ENV
# naming this file, which bash then reads in place of every other
# startup file. So this file leaves POSIX mode and reads the user's
# startup files itself, as bash would have (INVOCATION in bash(1)),
# and only then installs its hooks, around the user's own. A shell rio
# did not spawn can source it from `$RIO_SHELL_INTEGRATION/bash/rio.bash`;
# running it twice is a no-op. Builtins are spelled `builtin` so user
# functions of the same name are never called by accident.

[[ $- == *i* ]] || builtin return 0

if [[ -n "${RIO_BASH_INJECT+x}" ]]; then
    # Read once, then out of the environment: neither the user's files
    # nor any program they start should see rio's plumbing.
    builtin declare _rio_flags="$RIO_BASH_INJECT"
    builtin unset ENV RIO_BASH_INJECT
    if [[ -n "${RIO_BASH_ENV+x}" ]]; then
        builtin export ENV="$RIO_BASH_ENV"
        builtin unset RIO_BASH_ENV
    fi

    # Back to bash's own mode. Turning POSIX mode off undoes all it
    # changed but two: inherit_errexit stays on, and HISTFILE stays at
    # ~/.sh_history (rio says when the user had not set one).
    builtin set +o posix
    builtin shopt -u inherit_errexit 2>/dev/null
    if [[ -n "${RIO_BASH_HISTFILE+x}" ]]; then
        HISTFILE="$HOME/.bash_history"
        builtin unset RIO_BASH_HISTFILE
    fi

    if builtin shopt -q login_shell; then
        if [[ $_rio_flags != *--noprofile* ]]; then
            [[ -r /etc/profile ]] && builtin source /etc/profile
            # Only the first of these that is there, as bash does.
            for _rio_file in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
                if [[ -r $_rio_file ]]; then
                    builtin source "$_rio_file"
                    builtin break
                fi
            done
        fi
    elif [[ $_rio_flags != *--norc* ]]; then
        # The system-wide bashrc is wherever bash was built to read it
        # from: Debian and Arch use the first, Void the second, NixOS the
        # third. (Fedora's bash reads none; its ~/.bashrc sources
        # /etc/bashrc, which guards against a second run.)
        for _rio_file in /etc/bash.bashrc /etc/bash/bashrc /etc/bashrc; do
            if [[ -r $_rio_file ]]; then
                builtin source "$_rio_file"
                builtin break
            fi
        done
        _rio_file=${RIO_BASH_RCFILE:-$HOME/.bashrc}
        [[ -r $_rio_file ]] && builtin source "$_rio_file"
    fi
    builtin unset _rio_file _rio_flags RIO_BASH_RCFILE
fi

if [[ -z "${_rio_bash_hooked+x}" ]]; then
    _rio_bash_hooked=1

    # First before each prompt: close the command that just ran with its
    # status. After an empty line no command ran, and rio ignores a `D`
    # with no `C` before it. Hands the status on untouched, so the
    # user's own prompt commands still see it in `$?`.
    _rio_prompt_first() {
        builtin local status=$?
        builtin printf '\033]133;D;%s\a' "$status"
        builtin return "$status"
    }

    # Last before each prompt: the prompt starts here, in this
    # directory. bash has no hook for a directory change, so `cd x &&
    # make` reports x only at the next prompt. Control bytes could end
    # the OSC early and start a sequence of their own, so they go.
    _rio_prompt_last() {
        builtin local status=$?
        builtin printf '\033]133;A\a\033]7;kitty-shell-cwd://%s%s\a' \
            "${HOSTNAME//[[:cntrl:]]/}" "${PWD//[[:cntrl:]]/}"
        builtin return "$status"
    }

    # PROMPT_COMMAND is a list since bash 5.1, and may already be one.
    if [[ $(builtin declare -p PROMPT_COMMAND 2>/dev/null) == "declare -a"* ]]; then
        PROMPT_COMMAND=(_rio_prompt_first "${PROMPT_COMMAND[@]}" _rio_prompt_last)
    else
        PROMPT_COMMAND="_rio_prompt_first${PROMPT_COMMAND:+$'\n'$PROMPT_COMMAND}"$'\n'_rio_prompt_last
    fi

    # The command line was read and is about to run. PS0 is printed then
    # (bash 4.4 and later; before it, commands go unmarked and only the
    # prompts are reported).
    if (( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4) )); then
        PS0+='\e]133;C\a'
    fi
fi
