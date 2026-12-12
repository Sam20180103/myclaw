# 钉钉机器人接入（Stream 模式）

此版本只接收文本消息，钉钉长连接由 RustClaw 主动建立；没有新增 HTTP 路由，不需要公网 IP 或回调地址。单聊支持白名单内的企业成员；群聊默认关闭，配置群白名单后，只处理白名单成员 @ 机器人的消息。钉钉通道只走文本对话，不提供宿主机工具，不读取全局 MEMORY/USER 记忆；聊天会话按企业、会话、发送人隔离。

## 配置企业自建机器人

1. 在钉钉开放平台创建企业自建应用，开启机器人能力，消息接收模式选择 **Stream**。发布应用，只给测试成员可见。
2. 取得应用 Client ID、Client Secret、企业 Corp ID，以及允许使用机器人的员工 User ID（机器人回调中的 `senderStaffId`）。群聊另需 `conversationId`，不是群显示名；首次可只联调单聊。
3. 用已有的 RustClaw 模型配置。建议先用单独的 profile，从启动 RustClaw 的环境注入以下变量，不要提交密码或把它放进聊天：

| 环境变量 | 用途 |
|---|---|
| `RUSTCLAW_DINGTALK_ENABLED=1` | 启用；缺省关闭 |
| `RUSTCLAW_DINGTALK_CLIENT_ID` | 钉钉 Client ID |
| `RUSTCLAW_DINGTALK_CLIENT_SECRET` | 钉钉 Client Secret，从本机密钥管理注入 |
| `RUSTCLAW_DINGTALK_CORP_ID` | 只允许该企业的发送人 |
| `RUSTCLAW_DINGTALK_ALLOWED_USERS` | 逗号分隔的员工 User ID，非空 |
| `RUSTCLAW_DINGTALK_ALLOWED_GROUPS` | 可选；逗号分隔的群会话 ID，默认禁用群聊 |

4. 安装 Rust stable 和 `protoc`（网关同时编译飞书依赖；若不在 PATH，设置 `PROTOC` 的绝对路径）。在仓库目录运行 `cargo run -p rustclaw-gateway --bin rustclaw-gateway`。电脑需要能出站访问 `api.dingtalk.com`、`wss-open-connection.dingtalk.com`、`oapi.dingtalk.com` 和所配置的模型服务。日志出现 `DingTalk Stream connected` 后，用白名单员工账号私聊机器人发送「你好」。如果用群聊，确保机器人已入群，发送时必须 @ 它。
5. 试发第二句确认上下文；可用 `/clear` 清理当前会话或 `/stop` 停止处理。不支持图片、语音、卡片、主动推送和钉钉内工具审批。模型生成的回复可能发送到当前群内，请只加测试群。

## 验收与排障

- 不开钉钉开关不建立连接；缺少企业或员工白名单时通道不启动。未识别、未授权、空白及非文本消息不会进模型。
- 首次联调只留一个实例。确认相同消息不会重复处理，再断开恢复网络，观察 `disconnected; reconnecting` 和随后重新出现 `connected`。若连接不上，先检查对应域名的 HTTPS/WSS 出站以及应用发布状态，不要提交密钥作为排障材料。
- 程序先 ACK，再处理；按钉钉业务消息 ID 使用现有 SQLite 判重。ACK 不是回复已送达的确认，进程退出、工作队列满或会话回复地址已过期都可能丢失回复。回复不走主动发消息兜底，避免把内容发到其他会话。
- 自动测试：`cargo test -p rustclaw-gateway --lib dingtalk`。真实钉钉收发需用你发布的测试应用执行一次上述联调，单元测试不能替代。
- [钉钉 Stream 协议](https://open-dingtalk.github.io/developerpedia/docs/learn/stream/protocol/)
