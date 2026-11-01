# hachimi-httpforward-plugin

Hachimi-Edge V3 插件，将游戏 HTTP 请求和响应的原始 MessagePack 正文分别提交给 URA。

## 通知契约

每次 `WWWRequest.Post` 尝试生成独立的 Windows GUID，包括游戏重试。请求立即进入后台发送队列，成功解压的响应独立进入同一队列：

- `POST /notify/request`：压缩前的请求正文。
- `POST /notify/response`：解压后的响应正文。
- 两者均携带 `X-Hachimi-Request-Id`（非空 GUID，32 位十六进制 `N` 格式）和 `X-Hachimi-Game-Url`。
- 保留六个游戏请求头：`X-Hachimi-sid`、`X-Hachimi-app-ver`、`X-Hachimi-res-ver`、`X-Hachimi-viewerid`、`X-Hachimi-device`、`X-Hachimi-device-subtype`。字段名匹配不区分大小写。

0.2.0 需与支持此契约的 URA Host、GamePacketCollector 和 EventLogger 同步升级；消费者 SDK 为 `UmamusumeResponseAnalyzer` 2026.11.1.2。Host 拒绝缺失或格式错误的 RequestId。响应可以没有请求通知，响应分析仍可运行；采集上传和训练回合标记只消费匹配的 RequestId。

## 关联与生命周期

1. `HttpHelper.CompressRequest` 保存原始正文，以返回的压缩数组身份等待 `Post`。
2. `WWWRequest.Post` 精确取出正文，并把 RequestId、URL、headers 和通知配置绑定到请求对象。复用对象时替换前次尝试。
3. `WWWRequest.get_bytes` 将本次尝试绑定到实际返回的响应数组。
4. `HttpHelper.DecompressResponse` 只消费该输入数组的关联，并发送解压结果。
5. `WWWRequest.Dispose` 清理尚未消费的关联，包括超时、HTTP 错误及取消。

关联中的托管对象通过 GCHandle 保活并固定地址，取出、替换或淘汰时释放。所有托管访问都发生在 hook 调用线程；后台任务只持有自有正文和元数据。headers 通过 IL2CPP 字典方法枚举，不依赖字典内存布局。五个 hook 保留完整 `MethodInfo*` 签名；`Post` 返回 `void`。必需 API 或 hook 安装失败时撤销本轮安装并记录初始化失败。

发送队列容量为 256；待匹配压缩正文与活动请求各最多 64 条。队列满、关联缺失或发送失败均记录原因，以及已知的 URL、RequestId。通知不重试、不落盘补传；允许丢包。请求发送失败不阻止响应发送。禁止按 URL、正文或先后顺序猜测归属。

## 配置与构建

配置文件位于 `<game root>/hachimi/httpforward.json`；该文件不可读时读取同目录 `config.json` 中的现有 notifier 字段。

```json
{
  "notifier_host": "http://127.0.0.1:4693",
  "notifier_timeout_ms": 100
}
```

以上为默认值。菜单编辑有效值后保存，停止输入或关闭菜单后应用。每次 `Post` 固定目标与超时；配置修改从新的请求尝试起生效，已经排队的通知及其响应使用原配置。外部文件修改在插件启动时读取。

```powershell
cargo build --release --locked
```

产物为 `target/release/hachimi_httpforward_plugin.dll`。Release 禁用代理；Debug 使用环境或 Windows 系统代理。单次通知有总超时，不跟随重定向。

## 验证边界

日服静态调用链已确认成功路径为 `get_bytes → DecompressResponse`，超时、HTTP 错误和清理路径调用 `Dispose`。离线 packets 可复现先前 FIFO 因失败请求未出队而持续错位。

发布验收需在台服和日服分别检查正常通信、同接口连续请求、同对象重试、超时/HTTP 错误/取消后的下一次请求，确认 URL、六个 headers、正文与 RequestId 一致；同时检查 URA 离线、发送超时、队列满及孤立响应，并测量 hook 对游戏线程的开销。静态分析和模拟自检不能替代此项实机验收。
