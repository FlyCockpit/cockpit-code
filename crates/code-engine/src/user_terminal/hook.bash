# PROMPT_COMMAND of a user terminal, run once before its first prompt. Appends
# "<status> <1 if it was the proposed command, 0 if not, - if unknown>" to the
# private status file per command, and nothing else of it. The prompts do that
# in subshells, without commands that a user's DEBUG trap or set -x would show.
# No command or function is ever given a command's text.
unset PROMPT_COMMAND HISTCONTROL HISTIGNORE
__cockpit_file=$COCKPIT_TERMINAL_STATUS __cockpit_proposed=$COCKPIT_TERMINAL_COMMAND
__cockpit_once=$COCKPIT_TERMINAL_ONCE __cockpit_n=1 __cockpit_h=0 __cockpit_ran=0 __cockpit_e=
# Subshells inherit a DEBUG trap under set -T: __cockpit_on[...] is then unset.
__cockpit_on=(1) __cockpit_t=0 __cockpit_tT=1 __cockpit_same=0
unset COCKPIT_TERMINAL_STATUS COCKPIT_TERMINAL_COMMAND COCKPIT_TERMINAL_ONCE
history -c
shopt -s cmdhist lithist
# 2 if the submitted line, the one line of in-memory history, is the proposed
# command, 1 if not, 0 if it is not in the history.
__cockpit_compare() {
  set +eux
  # cmdhist and lithist keep a multi-line command as it was submitted.
  shopt -q cmdhist lithist || { builtin echo 0; return; }
  shopt -u nocasematch
  __cockpit_line=$(HISTTIMEFORMAT= builtin history 1)
  __cockpit_last='^ *([0-9]+)[* ] (.*)$'
  if [[ ! $__cockpit_line =~ $__cockpit_last ]] || ((BASH_REMATCH[1] < __cockpit_h)); then
    builtin echo 0
  elif [[ ${BASH_REMATCH[2]} == "$__cockpit_proposed" ]]; then
    builtin echo 2
  else
    builtin echo 1
  fi
}
# $1 is the status, $2 the number of the next line if this one may not have run.
__cockpit_record() {
  set +eux
  [ "${2:-2}" -gt "$__cockpit_n" ] || return 0
  __cockpit_flags=-01
  builtin echo "$1 ${__cockpit_flags:__cockpit_same:1}" >>"$__cockpit_file"
}
# Before bash 4.4 there is no PS0: which command ran stays unknown.
PS0='${__cockpit_e:$((__cockpit_ran=1,__cockpit_same=${__cockpit_on[__cockpit_t${-//[!T]/}]:+$({ __cockpit_compare; } 2>/dev/null)}+0,0)):0}'
if [ -z "$__cockpit_once" ]; then
  # \# grows with each executed line, HISTCMD with each submitted one.
  PS1='${__cockpit_on[__cockpit_t${-//[!T]/}]:+$({ __cockpit_record "$?" \#; } >/dev/null 2>&1)}${__cockpit_e:$((__cockpit_n=\#,__cockpit_h=HISTCMD,__cockpit_same=0)):0}'$PS1
else
  __cockpit_exit() {
    (__cockpit_record "$1") >/dev/null 2>&1
    exit "$1"
  }
  if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404)); then
    PROMPT_COMMAND='__cockpit_status=$?; ((!__cockpit_ran)) || __cockpit_exit "$__cockpit_status"'
  else
    # The history tells whether a line was submitted. A comment runs nothing.
    PS0=
    __cockpit_comment='^ *[0-9]+[* ][[:space:]]*(#.*)?$'
    __cockpit_prompt() {
      __cockpit_status=$? __cockpit_line=$(HISTTIMEFORMAT= builtin history 1)
      [ -n "$__cockpit_line" ] || return
      [[ $__cockpit_line =~ $__cockpit_comment ]] || __cockpit_exit "$__cockpit_status"
      history -c
    }
    PROMPT_COMMAND=__cockpit_prompt
  fi
fi
