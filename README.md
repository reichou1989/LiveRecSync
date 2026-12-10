# 直播录传 LiveRecSync

在飞牛 fnOS NAS 上录制直播，并把录制任务派发给远程 Debian VPS；VPS 按切片回传，NAS 合成大文件。

- NAS 端：fpk 应用（Go + Vue），统一网关访问，专用包用户运行，不改动 NAS 系统。
- VPS 端：单文件常驻程序，无入站端口，经 Hysteria 2 隧道与 NAS 通信。
- 开发文档：[开发文档.md](开发文档.md)

## 目录

```
cmd/liverecsync/        NAS 端程序
cmd/hysteria-poc/       Hysteria 2 嵌入验证工具（M0）
app/www/                NAS 端页面（构建时复制进 fpk）
fpk/                    fpk 包源目录（manifest、cmd、config、ui）
scripts/build-fpk.sh    构建 fpk（x86 / arm）
dist/                   fpk 产物
```

## 构建

```bash
# x86（默认）
FNPACK=/path/to/fnpack ./scripts/build-fpk.sh x86
# arm
FNPACK=/path/to/fnpack ./scripts/build-fpk.sh arm
```

需要 Go 1.24+ 与 [fnpack](https://developer.fnnas.com/docs/cli/fnpack)。签名使用本机已导入的开发者证书；`NOSIGN=1` 可跳过签名（仅本地调试）。

## 当前进度

- M0：Hysteria 2 核心库嵌入验证通过；fpk 外壳（网关页面 + 状态接口 + UDP 端口）可构建、可签名。
- 后续里程碑见开发文档第 12 章。

## 许可证

GPL-3.0，见 [LICENSE](LICENSE)。第三方组件许可见开发文档第 14 章。
