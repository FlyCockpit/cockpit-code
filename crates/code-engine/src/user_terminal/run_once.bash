# PROMPT_COMMAND of a run-once user terminal: exit with the status of the first command.
unset PROMPT_COMMAND HISTCONTROL HISTIGNORE HISTTIMEFORMAT
history -c
__cockpit_ran=0
if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404)); then
  PS0='${__cockpit_ran:$((__cockpit_ran=1,0)):0}'
  PROMPT_COMMAND='__cockpit_status=$?; ((!__cockpit_ran)) || exit $__cockpit_status'
else
  # No PS0: one line of in-memory history tells what was submitted, if
  # anything. A comment runs nothing.
  __cockpit_comment='^ *[0-9]+[* ][[:space:]]*(#.*)?$'
  __cockpit_prompt() {
    local status=$? line=$(builtin history 1)
    [ -n "$line" ] || return
    [[ $line =~ $__cockpit_comment ]] || exit $status
    history -c
  }
  PROMPT_COMMAND=__cockpit_prompt
fi
