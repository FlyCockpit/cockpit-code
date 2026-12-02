# First precmd (no argument) or preexec of a run-once user terminal: exit with
# the status of the first command.
unfunction precmd preexec
unset COCKPIT_TERMINAL_START
typeset -g +x PS1
PS1='%m%# '
if (( $+1 )); then
  precmd() { exit $? }
else
  preexec() { precmd() { exit $? } }
fi
