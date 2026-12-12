# ogit Design Taste（视觉真源）

ogit 遵循个人工具套件统一 Design Taste 真源：全局规则
`/root/.gemini/config/rules/design-taste.md` 与 nmem
`f496d2d6`（统一规范）、`c73b53ee`（Apple HIG 基线）、`733be32c`（ostore 32px Pill）。
改色先改本文，再改 `src/ui.html`。

## ogit 的定位映射

| 维度 | ogit 取舍 |
|---|---|
| 主题 | Light（阅读/浏览类，Apple 默认亮色）；终端区（代码块）保留深墨 `#1D1D1F` |
| 底/卡 | `#F5F5F7` 底 + 白卡，radius 16、发丝边 `rgba(15,23,42,.10)`、极弱阴影；弹窗 sheet radius 20 + 强阴影 |
| Accent | `#0071E3`（主按钮/焦点/链接，与 ostore 同源） |
| Honey `#C47A2C` | 品牌点睛（Logo 金点/引用边）+ 语义 Warn（私有标记）双通道，不做装饰彩虹 |
| 语义色 | OK `#2E7D32`、Warn `#C47A2C`、Danger `#C62828`、Info `#1565C0`，一律「语义色字 + 12% 软底」；状态圆点必带文字词（Public/Private、Signed in） |
| 控件 | Pill 32px 高 / 980px 圆角（ostore 同款）；`:active` scale(.97)；动效仅 opacity/transform + spring `cubic-bezier(.16,1,.3,1)` |
| 字体 | SF/system；标题负字距；数值/时间/SHA 一律 `tabular-nums`；正文 ≥12px |
| OTP | **6 独立槽位**（透明 overlay 输入驱动、无占位符、输满自动提交、失败红框+0.38s 抖动、粘贴支持），移植 oterm 范式并浅色适配；禁回退单输入框 |
| 文案 | 界面全英文（协议缩写 OTP/TOTP/URL/API/SHA/GC/README 保留）；服务端错误由 FE `errText()` 按 code 映射为英文；移动端：coarse pointer 触控目标 ≥40px、安全区 inset、底部 sheet 弹窗、代码 12.5px、Markdown 表格横滑 |
| 表格 | `table-layout: fixed` 防抖；就地反馈，不整页重绘，零轮询（导航驱动） |
| 无障碍 | `prefers-reduced-motion` 关动效、`prefers-reduced-transparency` 去毛玻璃、`:focus-visible` 焦点环 |
| Logo | 128 squircle 黑曜石壳（rx28）+ 右上暖琥珀微光 + 银白分支几何 + 暖金节点，页眉与 favicon 同源 |

## 禁忌

- 英文标签混排（`Trigger Live` 式）、OTP 单框占位符、灰底灰字一锅炖、无文案纯色状态点、
  为密度压到 10px 字号、hover 引起布局位移、装饰性渐变/光晕背景。

## 空间利用率（宽屏第一性）

依据 nmem `54608ac3`（「页面宽了、字号没放大、空间利用率不足」二驳教训）：

- **容器流式全宽**：shell `padding-inline: clamp(16px, 2.6vw, 48px)`，无 1080px 硬顶
  （1920 下内容约 95% 视口宽；禁固定窄容器冒充利用率）。
- **字号随视口缩放（fluid type scale）**：`--fs-body: clamp(13.5px, .5vw+7px, 16px)`、
  标题 `--fs-title: clamp(20px, 1vw+9px, 27px)`、等宽 `--fs-mono: clamp(11.5px, .35vw+6px, 13.5px)`；
  验收点：1440 下 body ≈14.2px，1920 下 body = 16px。
- **每行填满网格**：≥1200px 代码树与 README `1.65fr 1fr` 并排（互补面板配对）；
  ≥1100px 设置页前两卡 `1.2fr 1fr`；列表/详情页头有真实数据统计条
  （大小/分支/标签/默认分支/更新于；列表页总数/公开数/总大小），禁半空行与装饰性留白。
- **密度**：行内 padding 8–12（HIG），靠行高与字号换密度，不压到 11px 以下、不堆 chip 墙。
- README 正文 `max-width: 120ch` 保可读行长；卡片、代码块与表格全宽（横向滚动）。
