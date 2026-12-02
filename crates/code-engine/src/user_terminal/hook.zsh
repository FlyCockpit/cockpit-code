# First precmd (no argument) or preexec of a user terminal. Takes itself out of
# the environment, then writes "<status> <1 if it was the proposed command, else 0,
# - if unknown>" lines to the private status file, and nothing else of a command. The
# prompt does that by expansion: nothing runs that a user's DEBUG trap or set -x
# would see.
unfunction precmd preexec
typeset -gA __cockpit_is
typeset -g __cockpit_file=$COCKPIT_TERMINAL_STATUS __cockpit_all= __cockpit_s=
__cockpit_is[$COCKPIT_TERMINAL_COMMAND]=1
typeset -g +x PS1
PS1='%m%# '
if [[ -n $COCKPIT_TERMINAL_ONCE ]]; then
  # $1: the line as submitted.
  __cockpit_once() {
    typeset -g __cockpit_all=${+__cockpit_is[$1]}
    precmd() {
      __cockpit_s=$?
      { builtin print -r -- "$__cockpit_s $__cockpit_all" >>| "$__cockpit_file" } 2>/dev/null
      exit "$__cockpit_s"
    }
  }
  if (( $+1 )); then
    __cockpit_once "$1"
  else
    functions[preexec]=$functions[__cockpit_once]
  fi
elif zmodload zsh/mapfile zsh/parameter 2>/dev/null; then
  # The event number of the next line, or in preexec of this one.
  typeset -g __cockpit_n=$HISTCMD __cockpit_p= __cockpit_ok= __cockpit_kept=
  # A line that does not parse leaves an earlier failure's $? alone. Only when
  # that may have happened does a subshell check the line (which a DEBUG trap
  # would see; all else here, none does).
  __cockpit_parses() {
    { functions[__cockpit_line]=${history[$__cockpit_n]} } >/dev/null 2>&1
    builtin print -r -- "${functions[__cockpit_line]+y}"
  }
  PS1='${${:-${__cockpit_p::=$__cockpit_s}${__cockpit_s::=$?}${__cockpit_ok::=y}}:+}'
  PS1+='${${${(M)$((HISTCMD>__cockpit_n&&__cockpit_s&&__cockpit_s==__cockpit_p)):#1}:+${__cockpit_ok::="$({ __cockpit_parses } 2>/dev/null)"}}:+}'
  # With these on, that event may not be the submitted line.
  PS1+='${${__cockpit_kept::=${(M)${:-${options[histignorespace]}${options[histignoredups]}${options[histignorealldups]}${options[histnostore]}${options[histnofunctions]}${options[histreduceblanks]}${options[histallowclobber]}}:#offoffoffoffoffoffoff}}:+}'
  PS1+='${${${(M)$((HISTCMD>__cockpit_n)):#1}:+${${(M)__cockpit_ok:#*y}:+${__cockpit_all::=$__cockpit_all$__cockpit_s ${${__cockpit_kept:+${+__cockpit_is[${history[$__cockpit_n]}]}}:--}
}${mapfile[$__cockpit_file]::=$__cockpit_all}}${__cockpit_n::=$HISTCMD}}:+}%m%# '
fi
unset COCKPIT_TERMINAL_START COCKPIT_TERMINAL_STATUS COCKPIT_TERMINAL_COMMAND COCKPIT_TERMINAL_ONCE
