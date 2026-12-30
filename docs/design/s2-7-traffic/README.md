# S2-7 控制中心流量页

[Figma 总览](https://www.figma.com/design/5Bv9P6vn0N3KGbAoCPhk1w/Traffic-Console?node-id=39-44) ·
[窗口下钻](https://www.figma.com/design/5Bv9P6vn0N3KGbAoCPhk1w/Traffic-Console?node-id=39-46) ·
[Agent 和查询状态](https://www.figma.com/design/5Bv9P6vn0N3KGbAoCPhk1w/Traffic-Console?node-id=39-45)

画板包含机器、Agent、时间范围筛选，PASS/BLOCK 总数及趋势，历史规则排行，窗口和样本，以及目标版本 ACK。
原型可从总览进入窗口或 Agent 详情并返回。

页面在总览中加入可展开的源前缀排行，并在窗口列表补充拦截包数和上一页按钮。窗口详情将配置版本和规则索引分列，
并用普通详情区展示样本字段。Agent 详情把目标版本回执及诊断放在单独一组，关键状态随 API 数据显示。
页面提供中英文和窄屏布局。窗口列表翻页固定首次分页时的范围，回到第一页后可刷新恢复最近范围的实时查询。
