# 更新记录

每次发版都会在 `归档/<版本>/` 保存安装包和构建信息（版本、架构、时间、大小、SHA-256）。

## 0.0.16（2026-12-11，未签名，已确认修复目录授权）
- 按官方文档"应用权限/生命周期"要求：`cmd/main` 在特权身份下启动服务时用 `runuser` 降到包用户；安装/升级回调不再启动服务
- 目录授权 1003103 已解决（用户验证通过）；后端 API token 401 同期消失
- 状态页与诊断新增"进程用户/UID"

## 0.0.15（2026-12-11，未签名）
- 按官方文档"应用权限/生命周期"要求：`cmd/main` 在特权身份下启动服务时用 `runuser` 降到包用户
- `install_callback`/`upgrade_callback` 不再启动服务，只做文件准备，由系统以包用户启动
- 状态页与诊断新增"进程用户/UID"，用于确认服务实际运行身份

## 0.0.15（2026-12-11，未签名）
- 移除不需要的 nodejs_v22 依赖（0.0.14 的诊断性尝试，项目本身不依赖 Node）
- 保留与 liverecorder 一致的目录授权方式：sharedAccess + pickSharedFile（sidebarGroup + creatable），失败回退 pickUserFile

## 0.0.14（2026-12-11，未签名）
- 目录授权完全对齐"飞牛录播"（liverecorder）：`pickSharedFile` + sidebarGroup(myFiles/otherShare/external/favorites) + creatable，失败再退回 `pickUserFile`
- 权限声明改为 sharedAccess + userAcl + path
- manifest 增加 install_dep_apps=nodejs_v22 与 distributor（与两个参考应用一致）

## 0.0.13（2026-12-11，诊断版，未签名）
- 新增应用元数据对比诊断：读取 /vol1/@appmeta 下本应用与参考应用 autofilemover 的文件、已安装的 resource/manifest
- 补齐空的 wizard 文件（与参考应用结构一致）
- 本次为未签名构建（--nosign），用于验证签名是否影响本地安装的授权权限

## 0.0.12（2026-12-11）
- 权限声明补齐为与参考应用一致的 userAccess + userAcl + path
- 存储卡片新增"诊断授权"：显示应用元数据、已授权路径，以及后端两个授权查询接口的返回

## 0.0.11（2026-12-11）
- 目录授权改为参考"文件搬运工"的做法：内置同款 SDK（vendor/trim-web-app.esm.js），调用 `pickUserFile({directory:true})`，不再使用 sharedAccess
- `config/resource` 只声明 `trim.file.userAccess`
- 修复：新版 SDK 把授权错误作为返回值而非异常，之前失败时不会进入回退分支

## 0.0.10（2026-12-11）
- 目录授权：共享授权失败时自动改用"当前用户目录授权"（新增 `trim.file.userAccess`）
- 目录选择器限制为 myFiles 单选（宿主扩展模式的要求）
- manifest 显式声明 `disable_authorization_path=false`

## 0.0.9（2026-12-11）
- 开发者网址改为 GitHub 仓库地址（https://github.com/reichou1989/LiveRecSync）
- 开发文档中的 VPS 安装命令地址同步更新

## 0.0.8（2026-12-11）
- 设置页改为"左栏大项 + 右侧堆叠卡片"：录制（存储、录制）、网络、账号、系统（依赖与更新）
- 目录授权初始化补上 `appName`（修复 1003103 应用权限校验失败的前提）
- 依赖页增加 Hysteria 2 最新版本检查

## 0.0.7（2026-12-11）
- 设置导航分组调整，回传 UDP 端口移到网络
- 目录授权错误提示显示错误码
- 后端返回已授权目录列表（`TRIM_DATA_ACCESSIBLE_PATHS`）

## 0.0.6（2026-12-10）
- yt-dlp 改为按需下载（SHA-256 校验、可检查更新），安装包从 46 MB 降到 5.4 MB
- 全局数据层 + 页面保活，切换标签无加载等待
- 存储目录接入飞牛 `pickSharedFile` 授权
- 顶部栏固定、设置双栏、暗色提亮、响应式

## 0.0.5（2026-12-10）
- 设置、平台账号、直播间管理、yt-dlp 解析、Vue 3 界面
- SQLite 存储与凭证加密

## 0.0.4（2026-12-10）
- 运行用户兜底显示

## 0.0.3（2026-12-10）
- 修复应用中心无斜杠打开时状态接口 404

## 0.0.2（2026-12-10）
- 图标改为透明背景（取自 logo.png）

## 0.0.1（2026-12-10）
- M0：fpk 外壳、统一网关页面、状态接口、UDP 端口监听
