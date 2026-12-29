# 由 SSH exec 在选定身份下运行。外层用 /bin/sh，引用的 here-doc 只交给交互 Bash 读取。
if [ '@SUDO@' = 1 ]; then
    # sudo -H 的 SHELL 可能来自调用者，必须以提权后的账号记录为准。
    uid=$(/usr/bin/id -u) && entry=$(/usr/bin/getent passwd "$uid") || exit 1
    SHELL=${entry##*:}
    entry=${entry%:*}
    HOME=${entry##*:}
    SHELL=${SHELL:-/bin/sh}
    case "$HOME" in /*) cd "$HOME" || cd / || exit 1 ;; *) exit 1 ;; esac
    case "$SHELL" in /*) export HOME SHELL ;; *) exit 1 ;; esac
    unset uid entry
fi

case "${SHELL##*/}" in
    bash) ;;
    *) exec "${SHELL:-/bin/sh}" -l ;;
esac
if [ ! -d /dev/fd ] || { [ ! -x /usr/bin/base64 ] && [ ! -x /bin/base64 ]; }; then
    exec "$SHELL" -il
fi

# POSIX 启动入口让同一个交互式登录 Bash 在读取 profile 后安装钩子，不写远端配置或终端输入。
unset __kurumi_saved_env
if [ "${ENV+x}" ]; then export __kurumi_saved_env="$ENV"; fi
ENV=/dev/fd/9 exec "$SHELL" --posix -il 9<<'KURUMI_BASH_LOGIN'
set +o posix
exec 9<&-
unset ENV
if [[ ${__kurumi_saved_env+x} ]]; then export ENV="$__kurumi_saved_env"; fi
unset __kurumi_saved_env

# 与 Bash 登录顺序一致，用户配置只读取第一个可读文件。
if [[ -r /etc/profile ]]; then builtin . /etc/profile; fi
if [[ -r ~/.bash_profile ]]; then
    builtin . ~/.bash_profile
elif [[ -r ~/.bash_login ]]; then
    builtin . ~/.bash_login
elif [[ -r ~/.profile ]]; then
    builtin . ~/.profile
fi

# 编解码始终用系统程序，避免在恢复目录中按相对 PATH 查找可执行文件。
__kurumi_base64() {
    if [[ -x /usr/bin/base64 ]]; then /usr/bin/base64 "$@"; else /bin/base64 "$@"; fi
}

# 只在首次提示符前还原同一有效用户的绝对路径，失败时保留登录目录。
@RESTORE@

# 向客户端报告本代提示符的用户、空闲时限和逻辑目录，不改变命令的退出码。
__kurumi_report_directory() {
    local encoded idle="${TMOUT-}"
    if [[ -z $idle || ${#idle} -gt @MAX_DIGITS@ || $idle == *[!0123456789]* ]]; then
        idle=0
    fi
    encoded=$(builtin pwd -L 2>/dev/null | __kurumi_base64 2>/dev/null) || encoded=
    builtin printf '\033]@OSC_ID@;@TOKEN@;%s;%s;%s\007' "$EUID" "$idle" "${encoded//$'\n'/}"
    # Bash 自己保留提示符之前的退出码。返回非零会让开启 errexit 的会话意外退出。
    return 0
}

# 只读或关联数组由服务器管理。在子 Shell 区分 -a 和 -A，避免用户的 nocasematch 设置干扰。
if ! (builtin shopt -u nocasematch; [[ $(builtin declare -p PROMPT_COMMAND 2>/dev/null) =~ ^declare\ -[^[:space:]]*[rA] ]]); then
    # 仅在当前登录 Shell 追加，子 Shell 不应继承本代的目录报告。5.1 以前只支持标量。
    builtin export -n PROMPT_COMMAND
    if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
        PROMPT_COMMAND+=(__kurumi_report_directory)
    else
        PROMPT_COMMAND="${PROMPT_COMMAND-}"$'\n'__kurumi_report_directory
    fi
fi
KURUMI_BASH_LOGIN
