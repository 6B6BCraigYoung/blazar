# Blazar UI 开发与观察


## 启动本机开发版

在 `blazar-dev` 工作树根目录执行以下命令。首次 build 需具备项目的 macOS 工具链和资源。本机已构建的包可以直接用 start。执行前确认开发实例未在使用，start 会重启同一开发实例。

```sh
export BLAZAR_DEV_PROFILE=ui-dev
export BLAZAR_DEV_HOME="$PWD/target/dev-instance.noindex/ui-dev/home"
export BLAZAR_DEV_LINK_ACCOUNT=0 BLAZAR_MESH_DISCOVERY=0 BLAZAR_UI_DRIVER=0
mkdir -p -m 700 "$BLAZAR_DEV_HOME"
scripts/dev-instance.sh build
scripts/dev-instance.sh start
scripts/dev-instance.sh status
scripts/dev-instance.sh stop
```

已签名的应用位于 `target/dev-instance.noindex/ui-dev/Blazar Dev.app`。通过脚本或 Finder 打开，勿直接运行包内的二进制。签名包带有本机的绝对 HOME 路径，移动工作树或换机器后需要重新构建。开发数据在上述 HOME 内，清理 target 前需另存要保留的开发数据。默认没有正式版历史、账号和示例任务。用户截图用离线合成数据重现，正式版的数据库和使用中的窗口不参与测试。替换正式版前另行确认。

## 本机观察

登录用户的 LaunchAgent `ai.blazar.ui-observer` 每 15 秒对正式版采样。程序启动时从现有日志末尾和数据库当前记录开始，只写固定的非负整数指标。包括进程 CPU 和常驻内存、页面与主线程停顿、消息和任务计数、等待审批、队列及首条回复耗时。最多保留最近 7 个自然日，数据位于 `~/Library/Application Support/Blazar UI Observer/data/`。不保存对话、账号、网址、按键、屏幕或点击位置，无外部上报。正式版原有日志仍由正式版自行管理。

```sh
python3 -E -s -B scripts/observe/manage.py status
python3 -E -s -B scripts/observe/manage.py report --minutes 5
python3 -E -s -B scripts/observe/manage.py report --minutes 6 --at 2026-12-13T15:51
```

`--at` 是窗口结束时刻，默认用本地时间。排查具体反馈可取发生时间后 3 分钟作为终点，回溯 6 分钟。先看 samples、db_samples、web_samples、sample_gaps、max_sample_gap_s、capture_gap 和 probe_errors。相邻采样或窗口边缘间隔超过 30 秒计为空档，睡眠也会导致缺样。user_messages 包含代理转交的输入。first_reply_ms_avg 衡量同一轮最新输入至首条顶层助手消息，不能当成首个字显示的耗时。反馈由开发者结合报告分析，采样进程不自动判断或处置。

- 临时暂停至下次登录用 `python3 -E -s -B scripts/observe/manage.py stop`，恢复用 `start`。
- 重新安装或更新已复制的采集脚本用 `python3 -E -s -B scripts/observe/manage.py install`。
- 停用并移除自动启动用 `python3 -E -s -B scripts/observe/manage.py uninstall`，保留已有数据，卸载后不再自动清理。
- 开发版内的点击、输入事件次数和滚动批次统计默认关闭。在开发页设置 `localStorage.setItem('blazar.dev.ux','1')` 后重载，当前标签页的 `sessionStorage.getItem('blazar.dev.ux.summary')` 可查看汇总。双帧延迟只估计下次绘制机会。移除两个键并重载即可关闭。正式版没有启用此功能。

## 回归检查

```sh
cargo test --locked --offline -p blazar-web
node --test crates/web/tests/*.mjs
python3 -E -s -B -m unittest discover -s scripts/observe
scripts/test_dev_instance.sh
(cd crates/web && trunk build --release)
node crates/web/tests/ui_review.cjs crates/web/dist playwright target/ui-check.noindex/screens
node crates/web/tests/ui_review.cjs crates/web/dist playwright target/ui-check.noindex/light --light
```

最后两条的 playwright 参数可改为本地模块绝对路径。测试在离线浏览器拦截所有网络和 WebSocket，模拟一项未送达的回复，核对完整选项、跨入口锁定和草稿保留。旧版 dist 可用 `--baseline` 重现同一问题在右栏折叠、对话无卡片的情况。当前实测为 Chromium 深浅两种主题。Mac 开发实例另验签名、独立数据库和端口、页面加载及内嵌资源一致性。
