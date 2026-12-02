#!/usr/bin/env bash
# 里程碑推送：有代理就走代理，连不上就放弃，不阻塞里程碑完成。
#
# 用法：./scripts/push-milestone.sh
# 退出码永远是 0 —— 推送失败是正常情况（网络 / 权限 / token 过期），
# 不应该让里程碑收尾流程中断。结果写入 .git/push-last-status 供下次查看。
#
# 支持两种 remote：
#   HTTPS  → 用 git 的 http.proxy
#   SSH    → 生成 ssh 配置，用 ProxyCommand 包一层 HTTP CONNECT 隧道

set -uo pipefail

PROXY_HOST="${PROXY_HOST:-127.0.0.1}"
PROXY_PORT="${PROXY_PORT:-7890}"
PROXY="http://${PROXY_HOST}:${PROXY_PORT}"
REMOTE="origin"
TIMEOUT="${PUSH_TIMEOUT:-90}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# 必须是绝对路径：GIT_SSH_COMMAND 交给 ssh 后，工作目录不一定是仓库根
GIT_DIR="$(git rev-parse --absolute-git-dir 2>/dev/null)"
STATUS_FILE="${GIT_DIR}/push-last-status"

log() { printf '%s\n' "$*"; }

record() {
    {
        printf 'time:   %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        printf 'branch: %s\n' "${BRANCH:-unknown}"
        printf 'remote: %s\n' "${REMOTE_URL:-unknown}"
        printf 'result: %s\n' "$1"
        printf 'reason: %s\n' "${2:-}"
    } > "$STATUS_FILE" 2>/dev/null || true
}

if [ -z "$GIT_DIR" ]; then
    log "不在 git 仓库内，跳过推送"
    exit 0
fi

BRANCH="$(git rev-parse --abbrev-ref HEAD)"
if [ "$BRANCH" = "HEAD" ]; then
    log "处于 detached HEAD，跳过推送"
    record "skipped" "detached HEAD"
    exit 0
fi

REMOTE_URL="$(git remote get-url "$REMOTE" 2>/dev/null || true)"
if [ -z "$REMOTE_URL" ]; then
    log "没有配置远程 $REMOTE，跳过推送"
    record "skipped" "no remote"
    exit 0
fi

# ---- 1. 代理探测：只有真的通才启用 ----
proxy_ok=0
if command -v curl >/dev/null 2>&1; then
    if curl -s -o /dev/null --max-time 5 -x "$PROXY" https://github.com 2>/dev/null; then
        proxy_ok=1
    fi
fi

case "$REMOTE_URL" in
    git@*|ssh://*)
        if [ "$proxy_ok" = "1" ]; then
            log "代理可用：$PROXY（SSH over CONNECT）"
            node_bin="$(command -v node || true)"
            if [ -z "$node_bin" ]; then
                log "找不到 node，无法建立 SSH 隧道（scripts/ssh-proxy.js 需要 Node）"
                record "skipped" "node not found"
                exit 0
            fi
            proxy_js="${SCRIPT_DIR}/ssh-proxy.js"
            ssh_cfg="${GIT_DIR}/remotedog_ssh_config"

            # 用独立配置文件，避免在环境变量里堆多层引号
            # 显式指定密钥：默认会先试 id_ed25519（可能是别的平台用的），
            # 试错了才轮到 id_rsa，既慢又容易看到误导性的报错。
            ssh_key="${SSH_KEY:-}"
            {
                printf 'Host github.com\n'
                printf '  User git\n'
                if [ -n "$ssh_key" ]; then
                    printf '  IdentityFile %s\n' "$ssh_key"
                    printf '  IdentitiesOnly yes\n'
                fi
                printf '  ProxyCommand "%s" "%s" %%h %%p\n' "$node_bin" "$proxy_js"
                printf '  StrictHostKeyChecking accept-new\n'
                printf '  ConnectTimeout 15\n'
            } > "$ssh_cfg"

            export GIT_SSH_COMMAND="ssh -F ${ssh_cfg}"
        else
            log "代理不可用，SSH 尝试直连（22 端口大概率不通）"
            export GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=accept-new -o ConnectTimeout=15"
        fi
        ;;
    *)
        if [ "$proxy_ok" = "1" ]; then
            log "代理可用：$PROXY（HTTPS）"
            git config --local "http.https://github.com.proxy" "$PROXY"
        else
            log "代理不可用（$PROXY），HTTPS 尝试直连"
            git config --local --unset "http.https://github.com.proxy" 2>/dev/null || true
        fi
        ;;
esac

# ---- 2. 推送 ----
log "推送 $BRANCH 及标签 → $REMOTE_URL …"

# --follow-tags 只推 annotated tag，轻量标签（git tag m0 默认创建）会被漏掉，
# 所以显式用 --tags。-u 顺手把 upstream 追踪配上。
attempt=1
max_attempts="${PUSH_ATTEMPTS:-3}"
while : ; do
    output="$(GIT_TERMINAL_PROMPT=0 timeout "$TIMEOUT" \
        git push --tags -u "$REMOTE" "$BRANCH" 2>&1)"
    code=$?
    [ "$code" -eq 0 ] && break

    # 只对网络类失败重试：认证问题重试多少次都一样
    case "$output" in
        *"timed out"*|*"timeout"*|*"Connection closed"*|*"Could not resolve"*|*"Connection reset"*)
            if [ "$attempt" -lt "$max_attempts" ]; then
                log "第 $attempt 次失败（网络抖动），2 秒后重试…"
                attempt=$((attempt + 1))
                sleep 2
                continue
            fi
            ;;
    esac
    break
done

if [ "$code" -eq 0 ]; then
    log "推送成功"
    record "ok"
    exit 0
fi

# ---- 3. 失败分类：给出能直接执行的下一步 ----
hint=""
case "$output" in
    *"Could not read from remote repository"*)
        hint="认证被拒。SSH 检查公钥是否在仓库所有者账号；HTTPS 检查 PAT。"
        ;;
    *"Permission denied (publickey)"*)
        hint="GitHub 不认这把 SSH 密钥。确认公钥已加到仓库所有者账号的 Settings → SSH keys。"
        ;;
    *"Host key verification failed"*)
        hint="首次连接的主机密钥未被接受。手动跑一次 ssh -T git@github.com 确认指纹。"
        ;;
    *"Authentication failed"*|*"could not read Username"*)
        hint="没有可用凭据。HTTPS 需要在系统凭据管理器里配置 PAT。"
        ;;
    *"timed out"*|*"Timeout"*|*"Could not resolve host"*|*"Connection refused"*|*"Failed to connect"*)
        hint="网络不通。代理未运行时会这样，下次再试即可，本地提交不受影响。"
        ;;
    *"rejected"*|*"non-fast-forward"*)
        hint="远程有新提交。先 git pull --rebase 再推。"
        ;;
    *)
        hint="未知原因，看下面的原始输出。"
        ;;
esac

log "推送失败（退出码 $code），按规则放弃。"
log "  原因：$hint"
log "  原始输出（末 6 行）："
printf '%s\n' "$output" | tail -6 | sed 's/^/    /'
log "  本地提交已保留，不影响里程碑完成。状态记录在 $STATUS_FILE"
record "failed" "$hint"

# 故意返回 0：推送失败不阻塞里程碑
exit 0
