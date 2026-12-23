# 第三方声明与许可

直播录传（liverecsync）采用 MIT 许可，完整条款见 [LICENSE](LICENSE)。以下列出项目参考、依赖或随附分发的第三方组件与声明。

## DouyinLiveRecorder（平台接入思路参考）

- 项目：<https://github.com/ihmily/DouyinLiveRecorder>
- 许可：MIT License，Copyright (c) 2025 Hmily

本项目在实现直播平台适配时参考了该项目的平台接入思路、接口参数与错误码语义；抖音 `a_bogus` 签名算法按公开算法思路以 Rust 原生重写。参考项目中的第三方脚本、样例 Cookie、固定令牌、推送脚本等均未复制进本项目。

```text
MIT License

Copyright (c) 2025 Hmily

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Rust 依赖

项目依赖的版本由 `Cargo.lock` 锁定，主要包括：axum、tokio、tokio-util、reqwest（rustls-tls）、tokio-rustls、serde / serde_json、async-trait、chrono、uuid、tracing / tracing-subscriber、thiserror、anyhow、libc、fs2、chacha20poly1305、rand、hex、url、sha2、rcgen。各依赖按其自身许可分发（多为 MIT / Apache-2.0），版权归各自作者所有；完整依赖树与版本见 `Cargo.lock`。

## FFmpeg

- 项目：<https://ffmpeg.org/>
- 说明：FFmpeg 是独立开源项目，本项目**不捆绑其源码**，仅以独立子进程方式调用 `ffmpeg` / `ffprobe`，不链接其库。本机录制使用运行环境（飞牛 FNOS 系统）提供的 FFmpeg；远程主机使用远程组件管理流程获取并校验的静态构建。FFmpeg 的具体许可（LGPL / GPL，视构建配置而定）与源码获取方式以对应发行版及构建来源为准。

## Hysteria 2

- 项目：<https://github.com/HyNetworks/hysteria>
- 说明：Hysteria 2 是独立开源网络传输项目，本项目不捆绑其源码。远程主机部署时由 Agent 获取官方发布的二进制并按官方校验值校验后安装，以其上游项目许可为准。

## 飞牛 FNOS 官方 Web App SDK

`web/static/vendor/trim-web-app.js` 为 npm 包 [`@trimjs/web-app@0.7.0`](https://www.npmjs.com/package/@trimjs/web-app) 的原始分发文件（未修改），用于在飞牛宿主环境中调用目录选择等页面能力。其版权与使用条件归飞牛官方及原作者所有；上游包未单独声明独立的 `license` 字段，本项目仅原样随前端分发以接入飞牛宿主能力。

## 界面与图标

应用界面遵循项目既有的蓝白卡片视觉语言，前端代码、图标与界面素材由项目维护者制作并提供，随本项目按 MIT 许可分发；第三方 SDK、字体或组件除外。
