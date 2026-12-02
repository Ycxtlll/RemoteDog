#!/usr/bin/env bash
# 里程碑推送：有代理就走代理，连不上就放弃，不阻塞里程碑完成。
#
# 用法：./scripts/push-milestone.sh
# 退出码永远是 0 —— 推送失败是正常情况（网络 / 权限 / token 过期），
# 不应该让里程碑收尾流程中断。结果写入 .git/push-last-status 供下次查看。

set -uo pipefail

PROXY="http://127.0.0.1:7890"
REMOTE="origin"
TIMEOUT="${PUSH_TIMEOUT:-90}"
STATUS_FILE="$(git rev-parse --git-dir)/push-last-status"

log() { printf '%s\n' "$*"; }

record() {
    {
        printf 'time:   %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        printf 'branch: %s\n' "${BRANCH:-unknown}"
        printf 'result: %s\n' "$1"
        printf 'reason: %s\n' "${2:-}"
    } > "$STATUS_FILE" 2>/dev/null || true
}

if ! git rev-parse --git-dir >/dev/null 2>&1; then
    log "不在 git 仓库内，跳过推送"
    exit 0
fi

BRANCH="$(git rev-parse --abbrev-ref HEAD)"
if [ "$BRANCH" = "HEAD" ]; then
    log "处于 detached HEAD，跳过推送"
    record "skipped" "detached HEAD"
    exit 0
fi

# ---- 1. 代理探测：只有真的通才配置 ----
proxy_ok=0
if command -v curl >/dev/null 2>&1; then
    if curl -s -o /dev/null --max-time 5 -x "$PROXY" https://github.com 2>/dev/null; then
        proxy_ok=1
    fi
fi

if [ "$proxy_ok" = "1" ]; then
    log "代理可用：$PROXY"
    git config --local "http.https://github.com.proxy" "$PROXY"
else
    log "代理不可用（$PROXY），尝试直连"
    git config --local --unset "http.https://github.com.proxy" 2>/dev/null || true
fi

# ---- 2. 推送 ----
log "推送 $BRANCH 及标签 → $REMOTE …"
output="$(GIT_TERMINAL_PROMPT=0 timeout "$TIMEOUT" \
    git push --follow-tags "$REMOTE" "$BRANCH" 2>&1)"
code=$?

if [ "$code" -eq 0 ]; then
    log "推送成功"
    record "ok"
    exit 0
fi

# ---- 3. 失败分类：给人能看懂的下一步 ----
hint=""
case "$output" in
    *"403"*|*"Permission to"*|*"denied"*)
        hint="当前 git 凭据没有该仓库的写权限。检查 credential.helper 缓存的账号是否属于仓库所有者。"
        ;;
    *"Authentication failed"*|*"could not read Username"*|*"terminal prompts disabled"*)
        hint="没有可用凭据。需要在系统凭据管理器里配置该账号的 Personal Access Token。"
        ;;
    *"timed out"*|*"Could not resolve host"*|*"Connection refused"*|*"Failed to connect"*)
        hint="网络不通。若代理未运行可忽略；已有本地提交，下次里程碑会再试。"
        ;;
    *"rejected"*|*"non-fast-forward"*)
        hint="远程有新提交。先 git pull --rebase 再推。"
        ;;
    *)
        hint="未知原因，看上面原始输出。"
        ;;
esac

log "推送失败（退出码 $code），按规则放弃。"
log "  原因：$hint"
log "  本地提交已保留，不影响里程碑完成。状态记录在 $STATUS_FILE"
record "failed" "$hint"

# 故意返回 0：推送失败不阻塞里程碑
exit 0
