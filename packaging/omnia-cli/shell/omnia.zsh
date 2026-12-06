# Omnia shell integration for zsh.
#
# Two things, both only in an interactive shell:
#
# A sentence typed at the prompt is answered. A line that is not a command
# reaches zsh's command_not_found_handler, the last thing it tries, so real
# commands never get here and run exactly as before. There `omni intent`
# looks at the line. A question ("is my disk full") is answered from what the
# machine shows; a request ("back up my photos every night") is offered for
# building, with the command it would run, and built only on a yes. Anything
# else -- a typo, a program that is not installed -- fails as it always has.
# zsh treats a trailing ? as a pattern and stops at "no matches found" before
# any handler runs, so leave the ? off, or use `omni chat`. OMNIA_INTENT=0
# turns this off.
#
# When a command fails, print one dim line under it:
#
#     exit 1 · type 'why' to see what happened
#
# and remember what failed, so that `why` can explain it. No model is asked
# unless you type `why`, and nothing is ever re-run.
#
# Add to ~/.zshrc:
#
#     . /usr/share/omnia/shell/omnia.zsh
#
# OMNIA_WHY_CAPTURE=1, set before this loads, also keeps what failed commands
# print on stderr, so `why` can read the error message itself. It is off by
# default because it puts a pipe where the terminal was on every command's
# stderr: programs that check for a terminal there (for colour, progress bars
# or a password prompt) behave as if piped. OMNIA_WHY=0 turns the hint off.

# Interactive zsh only, and once per shell.
[[ -o interactive ]] || return 0
[[ -z ${__omnia_why_loaded-} ]] || return 0
(( $+commands[omni] )) || return 0
typeset -g __omnia_why_loaded=1

# --- sentences typed at the prompt -------------------------------------------

if [[ ${OMNIA_INTENT-1} != 0 ]]; then
	# Whatever handler was here before keeps everything that is not a
	# sentence.
	if (( $+functions[command_not_found_handler] )); then
		functions[__omnia_intent_previous]=$functions[command_not_found_handler]
	fi
	# Only at a terminal: a line from a pipe or a file is not someone typing.
	# Exit 127 from omni means "not a sentence", and the line fails as usual.
	command_not_found_handler() {
		if [[ -t 0 && -t 1 ]]; then
			command omni intent -- "$@"
			local exit_status=$?
			(( exit_status == 127 )) || return $exit_status
		fi
		if (( $+functions[__omnia_intent_previous] )); then
			__omnia_intent_previous "$@"
			return $?
		fi
		print -ru2 -- "zsh: command not found: $1"
		return 127
	}
fi

# --- the why hint ------------------------------------------------------------

[[ ${OMNIA_WHY-1} != 0 ]] || return 0

zmodload zsh/datetime 2>/dev/null
zmodload -F zsh/stat b:zstat 2>/dev/null
autoload -Uz add-zsh-hook

# Where the record goes: the same directory `omni why` reads, and refused
# unless it is ours. The /tmp fallback is shared with every other user, who
# could otherwise create it first and feed us a record of their choosing.
() {
	local base dir
	if [[ -n ${XDG_RUNTIME_DIR-} && $XDG_RUNTIME_DIR == /* && -d $XDG_RUNTIME_DIR ]]; then
		base=$XDG_RUNTIME_DIR/omnia
	else
		base=/tmp/omnia-$EUID
	fi
	for dir in $base $base/why; do
		if [[ ! -e $dir ]]; then
			(umask 077 && mkdir -- $dir) 2>/dev/null || return 1
		fi
		[[ -d $dir && ! -L $dir && -O $dir ]] || return 1
	done
	typeset -g __omnia_why_dir=$base/why
} || return 0

# Offer plain `why` only if that name is free. Otherwise the hint says
# `omni why`, which always works.
if ! whence -w why >/dev/null; then
	why() { OMNIA_WHY_SHELL=$$ command omni why "$@" }
	typeset -g __omnia_why_hint=why
else
	typeset -g __omnia_why_hint='omni why'
fi

__omnia_why_size() {
	local -a size
	zstat -A size +size -- $1 2>/dev/null && print -r -- $size[1]
}

if [[ ${OMNIA_WHY_CAPTURE-} == 1 && -t 2 ]]; then
	typeset -g __omnia_why_log=$__omnia_why_dir/$$.stderr
	: >| $__omnia_why_log
	# Keep a copy of stderr while still showing it. zsh draws its prompt on
	# the terminal, not stderr, so the copy holds only what commands print.
	exec {__omnia_why_tty}>&2
	exec 2> >(exec tee -a -- $__omnia_why_log >&$__omnia_why_tty)
fi

typeset -g __omnia_why_command=
typeset -g __omnia_why_start=

__omnia_why_preexec() {
	__omnia_why_command=$1
	if [[ -n ${__omnia_why_log-} ]]; then
		__omnia_why_start=$(__omnia_why_size $__omnia_why_log)
	fi
}

__omnia_why_precmd() {
	local exit_status=$?
	local command=$__omnia_why_command
	__omnia_why_command=
	# A bare Enter runs no preexec, and must not repeat the hint.
	[[ -n $command ]] || return 0

	case $exit_status in
		0|130|141|148) return 0 ;; # success, Ctrl-C, a closed pipe, Ctrl-Z
	esac

	# Exiting 1 is how these answer "no", not how they fail.
	local first=${command%%[[:space:]]*}
	case $first in
		why|omni) return 0 ;;
		grep|egrep|fgrep|zgrep|rg|ag|ack|test|'['|'[['|diff|cmp|false|which|pgrep|pidof)
			[[ $exit_status == 1 ]] && return 0 ;;
	esac

	{
		print -r -- "status $exit_status"
		print -r -- "time ${EPOCHSECONDS:-0}"
		print -r -- "cwd $PWD"
		if [[ -n ${__omnia_why_log-} && -n $__omnia_why_start ]]; then
			print -r -- "stderr_start $__omnia_why_start"
			print -r -- "stderr_end $(__omnia_why_size $__omnia_why_log)"
		fi
		print -r -- "command $command"
	} >| $__omnia_why_dir/$$.failure 2>/dev/null || return 0

	# To the terminal itself, so it is never mistaken for the command's output
	# and never lands in a log or a pipe.
	if { : >/dev/tty } 2>/dev/null; then
		if [[ -n ${NO_COLOR-} ]]; then
			print -r -- "exit $exit_status · type '$__omnia_why_hint' to see what happened" >/dev/tty
		else
			print -r -- $'\e[2m'"exit $exit_status · type '$__omnia_why_hint' to see what happened"$'\e[0m' >/dev/tty
		fi
	fi
}

add-zsh-hook preexec __omnia_why_preexec
# First, so $? is still the failed command's when it is read.
precmd_functions=(__omnia_why_precmd ${precmd_functions:#__omnia_why_precmd})
