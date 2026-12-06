# Omnia shell integration for bash.
#
# Two things, both only in an interactive shell:
#
# A sentence typed at the prompt is answered. A line that is not a command
# reaches bash's command_not_found_handle, the last thing it tries, so real
# commands never get here and run exactly as before. There `omni intent`
# looks at the line. A question ("is my disk full") is answered from what the
# machine shows; a request ("back up my photos every night") is offered for
# building, with the command it would run, and built only on a yes. Anything
# else -- a typo, a program that is not installed -- fails as it always has.
# OMNIA_INTENT=0 turns this off.
#
# When a command fails, print one dim line under it:
#
#     exit 1 · type 'why' to see what happened
#
# and remember what failed, so that `why` can explain it. No model is asked
# unless you type `why`, and nothing is ever re-run.
#
# Loaded by /etc/profile.d/omnia.sh for login shells and from /etc/bash.bashrc
# on Omnia images. Anywhere else, add to ~/.bashrc:
#
#     . /usr/share/omnia/shell/omnia.bash
#
# OMNIA_WHY_CAPTURE=1, set before this loads, also keeps what failed commands
# print on stderr, so `why` can read the error message itself. It is off by
# default because it puts a pipe where the terminal was on every command's
# stderr: programs that check for a terminal there (for colour, progress bars
# or a password prompt) behave as if piped. OMNIA_WHY=0 turns the hint off.

# Interactive bash only, and once per shell. A script must fail exactly as it
# always has.
case $- in *i*) ;; *) return 0 ;; esac
[ -n "${BASH_VERSION-}" ] || return 0
[ -z "${__omnia_why_loaded-}" ] || return 0
command -v omni >/dev/null 2>&1 || return 0
__omnia_why_loaded=1

# --- sentences typed at the prompt -------------------------------------------

if [ "${OMNIA_INTENT-1}" != 0 ]; then
	# Whatever handler was here before (Ubuntu's suggests a package to
	# install) keeps everything that is not a sentence.
	if declare -F command_not_found_handle >/dev/null; then
		__omnia_intent_def=$(declare -f command_not_found_handle)
		eval "__omnia_intent_previous${__omnia_intent_def#command_not_found_handle}"
		unset __omnia_intent_def
	fi
	# Only at a terminal: a line from a pipe or a file is not someone typing.
	# Exit 127 from omni means "not a sentence", and the line fails as usual.
	command_not_found_handle() {
		if [ -t 0 ] && [ -t 1 ]; then
			command omni intent -- "$@"
			local status=$?
			[ "$status" = 127 ] || return "$status"
		fi
		if declare -F __omnia_intent_previous >/dev/null; then
			__omnia_intent_previous "$@"
			return $?
		fi
		printf '%s: command not found\n' "$1" >&2
		return 127
	}
fi

# --- the why hint ------------------------------------------------------------

[ "${OMNIA_WHY-1}" != 0 ] || return 0

# Where the record goes: the same directory `omni why` reads, and refused
# unless it is ours. The /tmp fallback is shared with every other user, who
# could otherwise create it first and feed us a record of their choosing.
__omnia_why_setup() {
	local base
	if [ -n "${XDG_RUNTIME_DIR-}" ] && [ "${XDG_RUNTIME_DIR#/}" != "$XDG_RUNTIME_DIR" ] &&
		[ -d "$XDG_RUNTIME_DIR" ]; then
		base=$XDG_RUNTIME_DIR/omnia
	else
		base=/tmp/omnia-$EUID
	fi
	local dir
	for dir in "$base" "$base/why"; do
		if [ ! -e "$dir" ]; then
			(umask 077 && mkdir -- "$dir") 2>/dev/null || return 1
		fi
		[ -d "$dir" ] && [ ! -L "$dir" ] && [ -O "$dir" ] || return 1
	done
	__omnia_why_dir=$base/why
}
__omnia_why_setup || { unset -f __omnia_why_setup; return 0; }
unset -f __omnia_why_setup

# Offer plain `why` only if that name is free. Otherwise the hint says
# `omni why`, which always works.
if [ -z "$(type -t why)" ]; then
	why() { OMNIA_WHY_SHELL=$$ command omni why "$@"; }
	__omnia_why_hint=why
else
	__omnia_why_hint='omni why'
fi

# PS0 is expanded after a command line is read and before it runs. The
# substring below is always empty; evaluating its length sets a flag, which is
# how the prompt hook tells a command that ran from a bare Enter without
# forking anything. (A bare Enter leaves $? as it was, and must not repeat
# the hint.)
__omnia_why_x=x
PS0=${PS0-}'${__omnia_why_x:0:$((__omnia_why_ran=1,0))}'

if [ "${OMNIA_WHY_CAPTURE-}" = 1 ] && [ -t 2 ]; then
	__omnia_why_log=$__omnia_why_dir/$$.stderr
	: >|"$__omnia_why_log"
	# Keep a copy of stderr while still showing it. The offsets taken around
	# each command say which part of the copy is that command's.
	exec {__omnia_why_tty}>&2
	exec 2> >(exec tee -a -- "$__omnia_why_log" >&"$__omnia_why_tty")
	PS0=$PS0'$(stat -c %s -- "$__omnia_why_log" >|"$__omnia_why_dir/$$.start" 2>/dev/null)'
fi

__omnia_why_precmd() {
	local status=$?
	local ran=${__omnia_why_ran-}
	__omnia_why_ran=
	[ -n "$ran" ] || return 0

	case $status in
	0 | 130 | 141 | 148) return 0 ;; # success, Ctrl-C, a closed pipe, Ctrl-Z
	esac

	local command
	command=$(HISTTIMEFORMAT= builtin history 1)
	# "  123* make" -> "make"
	command=${command#"${command%%[![:space:]]*}"}
	command=${command#"${command%%[!0-9]*}"}
	command=${command#\*}
	command=${command#"${command%%[![:space:]]*}"}
	[ -n "$command" ] || return 0

	# Exiting 1 is how these answer "no", not how they fail.
	local first=${command%%[[:space:]]*}
	case $first in
	why | omni) return 0 ;;
	grep | egrep | fgrep | zgrep | rg | ag | ack | test | '[' | '[[' | diff | cmp | false | which | pgrep | pidof)
		[ "$status" = 1 ] && return 0
		;;
	esac

	local record=$__omnia_why_dir/$$.failure
	{
		printf 'status %s\ntime %s\ncwd %s\n' "$status" "${EPOCHSECONDS-0}" "$PWD"
		if [ -n "${__omnia_why_log-}" ] && [ -r "$__omnia_why_dir/$$.start" ]; then
			printf 'stderr_start %s\nstderr_end %s\n' \
				"$(<"$__omnia_why_dir/$$.start")" \
				"$(stat -c %s -- "$__omnia_why_log" 2>/dev/null)"
		fi
		printf 'command %s\n' "$command"
	} >|"$record" 2>/dev/null || return 0

	# To the terminal itself, so it is never mistaken for the command's output
	# and never lands in a log or a pipe.
	if { : >/dev/tty; } 2>/dev/null; then
		if [ -n "${NO_COLOR-}" ]; then
			printf "exit %s · type '%s' to see what happened\n" "$status" "$__omnia_why_hint" >/dev/tty
		else
			printf "\033[2mexit %s · type '%s' to see what happened\033[0m\n" "$status" "$__omnia_why_hint" >/dev/tty
		fi
	fi
}

# First, so $? is still the failed command's when it is read. Bash 5.1 made
# PROMPT_COMMAND an array; both forms are kept as they were found.
if [ "$(declare -p PROMPT_COMMAND 2>/dev/null | cut -c1-10)" = "declare -a" ]; then
	PROMPT_COMMAND=(__omnia_why_precmd "${PROMPT_COMMAND[@]}")
else
	PROMPT_COMMAND="__omnia_why_precmd${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
fi
