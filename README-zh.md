# mnestic

> mnestic 是 [CozoDB](https://github.com/cozodb/cozo) 的一个独立维护的分支（fork），专注于成为**智能体记忆（agentic memory）**的底层引擎。mnestic **不是**官方 CozoDB，也未获其原作者背书或与之关联。原始设计的全部功劳归于 Ziyang Hu 与 Cozo Project Authors。详见 [`FORK.md`](FORK.md) 与 [`CHANGELOG-FORK.md`](CHANGELOG-FORK.md)。以下为保留的上游 CozoDB 文档。

---

<img src="static/logo_c.png" width="200" height="175" alt="Logo">

[![Crates.io](https://img.shields.io/crates/v/mnestic)](https://crates.io/crates/mnestic) [![PyPI](https://img.shields.io/pypi/v/mnestic)](https://pypi.org/project/mnestic/)

# Cozo 数据库

## mnestic 相比 CozoDB 新增的能力

上游最后一次提交停留在 2024-12-04。mnestic 在其之上继续维护引擎，并新增以下能力：

- **图投影缓存** —— `::graph create G { edges: knows }` 命名一份常驻内存的邻接结构，
  十二个图算法可跨查询复用，而不必每次调用都重新扫描边关系并重建 CSR。**始终新鲜**：
  投影绝不会返回与消费事务自身扫描不一致的数据；对源关系的写入会立即释放由它构建的邻接结构。
  （[规格说明](docs/specs/graph-projection.md)）
- **预算加权遍历** —— `BudgetedTraversal` 从一组种子节点出发，按非负权重做
  最廉价优先扩展，受**全局去重节点预算**约束（另有可选的代价上限与精确跳数上限），
  并支持扩展过程中的准入门控，为每个被采纳的节点输出 `(cost, parent, depth)`。
  构造即确定性、可中断，并可消费图投影缓存 —— 这是“用搜索命中周围最廉价的图邻域
  填满固定上下文窗口”所需的原语。
  （[规格说明](docs/specs/budgeted-traversal.md)）
- **双时态（bitemporal）** —— `TxTime` 列类型与崩溃安全的单调提交时钟、`:as_of` 读取、
  两级 `(有效时间, 事务时间)` 解析，以及 `::history` / `::history_gc` / `::evict`。
  （[规格说明](docs/specs/bitemporality.md)）
- **日历感知的日期时间库** —— 分量提取函数（`dt_year` … `dt_dow`）、`dt_trunc`、
  日历感知的 `dt_add` / `dt_diff`、带时区的 `dt_format`，以及 `dt_to_validity` ——
  从浮点 Unix**秒**到 `Validity` 整数微秒的有类型桥接，使时间戳以 validity 的身份
  抵达有效时间轴，而不再是一个引擎必须猜测其单位的裸数字。
- **来源半环（provenance semirings）** —— 递归中用户自定义的吸收性合并
  （`Db::register_custom_aggr`）、返回前 *k* 条推导及其证据链的 `min_cost_k` 有界 meet 聚合，
  以及基于重算的信念修订 `:reconcile`。
  （[规格说明](docs/specs/provenance-semirings.md)）
- **天际线 / Pareto 前沿聚合** —— `pareto_min` / `pareto_max` 按组保留数值向量上的
  非支配集（原生逐分量支配），从而呈现一个*争议集*（contested set）—— 若干个彼此都不占优的
  答案 —— 而非坍缩为单一赢家。可从任意绑定通过普通的 `run_script` 调用；任意调用方自定义的
  支配关系则可在 Rust 中经 `register_bounded_meet_aggr` 使用。
  （[规格说明](docs/specs/antichain-bounded-meet.md)）
- **引擎内混合检索** —— 以单个可被 Datalog 组合的 fixed rule，对向量、全文与图三路结果做
  RRF 倒数排名融合，并支持 MMR 多样化。每一路都可选，且图路可作为预算化的最廉价优先扩展运行
  —— 以向量/全文命中作为种子 —— 用检索命中周围最廉价的图邻域填满固定的上下文预算。
- **只读 Cypher** —— 将 openCypher 子集翻译为 CozoScript（alpha；`cypher` feature，默认关闭）。
  （[规格说明](docs/specs/cypher-read.md)）
- **存储 / 命名查询** —— `::query create/list/show/run/remove` 可持久化复用的只读规则，
  参数可选类型与默认值。既可按名称运行，也可像普通规则原子一样调用；原子形式会在 magic-set
  重写前进行卫生式命名空间拼接，因此调用方绑定可沿整条存储规则链向下专化。
  （[规格说明](docs/specs/stored-queries.md)）
- **原子化 Parquet / Arrow 导入** —— 受 feature 控制的宿主 API 可在单个事务中，
  将一个本地 Parquet 或 Arrow IPC 文件导入已有关系；调用方可显式设置转换与资源上限，
  返回报告会列出需要重建的搜索索引。
  （[规格说明](docs/specs/parquet-arrow.md)）
- **候选集限定的全文检索** —— `candidates:` 可在 top-k 截断之前，将 FTS 原子的
  合格文档限制为一组基础关系主键，同时保留合格文档基于全语料库统计的 BM25 分数。
  （[规格说明](docs/specs/fts-candidates.md)）
- **更快的查找与计划** —— 等值下推把后置过滤的点查转为按键定位（5k 行实测约 28×），
  另有确定性贪心连接重排序与默认开启的因子化 `count()` 重写。
- **非阻塞的向量索引构建** —— HNSW 改为内存中并行构建，不再让读操作阻塞数分钟；
  搜索路径上的邻居向量通过 RocksDB `MultiGet` 批量获取。
- **可运维的损坏恢复** —— `::reindex` 依据数据库中已存储的索引配置，就地重建关系的
  HNSW / FTS / LSH 索引：批量导入与备份恢复都不会维护这些索引，而现在它们的修复路径
  不再是“先删除、再手工复原创建脚本”；`::repair_corrupt` 精确删除被截断的元组，
  而不必丢弃整个未通过完整性检查的数据库。
- **真正生效的可中断性** —— `::kill` 与 `:timeout` 能中断正在运行的查询，
  包括耗时较长的图邻接结构构建。
- **受治理多语句事务** —— 原生 Rust 宿主工作器在取消与清理完成前
  持有准入名额，提供统一截止时间、空闲等待上限、语句内存限制与警告刷新。
  任一查询错误都会回滚事务，旧 API 仍可使用。
  （[契约](docs/specs/governed-transactions.md)）

其余部分 —— CozoScript、存储引擎、数据模型 —— 均为上游 CozoDB，除非
[`CHANGELOG-FORK.md`](CHANGELOG-FORK.md) 中另有说明。

## 0.21.0 新增

**更快的写入与读取：紧凑的 HNSW 布局、全文检索 top-k 排序、时态关系键控连接，以及默认持久化的 BM25 统计。**

- **新建 HNSW 索引采用 v2 布局：** 每个顶点的出边打包为一行，并为每条边保留精确的反向边行，读取邻居只需一次点查，剪枝与删除无需扫描。在 `hnsw_ab` 测试（20,000 个向量，RocksDB）中，插入成本比 v1 布局低 39–51%，100 行事务时间提交持锁时间减少 64–70%，召回率不变。现有索引在 `::reindex` 之前保持 v1；`::hnsw create … { layout: 1 }` 可继续使用旧布局。两种布局下索引都可作为图关系读取（`*rel:idx{layer: 0, fr_id, to_id, dist}`）。
- **全文检索：** 单词与 `OR` 查询只对前 k 个结果排序（40 万文档上 16 ms，原为 33–40 ms）；`lookup:` / `lookup_bind:` 可按另一个同键关系的列过滤排序结果；RocksDB 默认启用并由引擎维护持久化 BM25 语料统计，写入提交期间检索不再重扫索引（40 万块、每秒 20 次写入下全文 p99：3,364 → 51 ms）。
- **时态关系键控连接：** 绑定事务时间或有效时间关系完整键的连接改为直接定位，不再物化整个关系（16 万行关系上 255 → 18 ms）。
- **修复：** `true` 后跟空白时求值为 `true`（自 0.8.0 起误为 `false`）；事务时间关系上的 FTS `candidates` 使用逻辑键；SST 导入不再残留空的暂存文件。

**升级前须知：** 0.20.0 及更早版本无法读取 v2 HNSW 索引。全文检索同分结果改按文档键升序排列，`f32` 向量的 HNSW 距离末位可能不同。存储格式不变；`mnestic-rocks` 升至 0.1.15。详见 [`CHANGELOG-FORK.md`](CHANGELOG-FORK.md)。

## 0.20.0 起

**完整的事务时间（`TxTime`）索引、触发器、图投影与保留历史的备份恢复，以及键控查询计划、原生并行 `hybrid_search` 与 GCC 15+ RocksDB 编译修复。**

- **事务时间当前信念索引、`:as_of` 向量检索、触发器、图投影与历史导出/导入：** FTS、HNSW、LSH 与二级 B 树索引（`::index create`）、提交区段触发器（`::set_triggers` `on put`/`on rm`）与缓存 `::graph` 投影现均支持 `tt-only` 关系（RocksDB 上采用 `SortedKvArena` SST 离线回填与 `WRITE_ONLY` 影子双写）；`:as_of` 向量检索采用有界精确历史扫描（`hnsw_history_scan`，200,000 行上限）；`export_txtime_state` / `import_relations_with_history` / `import_from_backup` 完整保留 `TxTime` 历史、`gc_floor` 与单调 `tt_hwm`。
- **查询计划键控点查与存储否定：** 尾部等式、全键非邻接值连接（`stored_point_join`）与存储否定（`stored_neg_point_join`）改用键控点查；缺少索引的存储连接在 `::explain` 中输出 `missing_index_advisory` 并在 `::warnings` 中记录 `query.missing_index`。
- **原生并行 `hybrid_search` 与 HNSW/FTS 查询优化：** 单快照并行执行向量、全文与图分支（`GraphLeg` 新增 `target_relation`/`target_node_col`/`target_id_col`/`limit`），RocksDB 默认 128 MiB 块缓存、原始 KV 邻居解码与零分配 FTS 倒排快速路径。
- **运维诊断与 GCC 15+ 修复：** 共享存储 ID 在打开时通过 `::warnings` 报告 `storage.relation_id_collision`；`mnestic-rocks` 升至 **0.1.14** 修复 GCC 15+ 缺少 `<cstdint>` 的编译问题。

存储格式不变，现有数据库无需迁移；`mnestic-rocks` 升至 0.1.14。

## 0.19.4 起

**全文索引中指向已删除行的倒排项不再使检索失败。** 检索会读取每个命中结果对应的行；此前只要有一行缺失就报 `corrupted index`，一条残留的倒排项会让所有命中它的查询失败。现在检索跳过该命中，由下一个最佳结果补位，并记录 `fts.dangling_posting` 警告（`::warnings`）；`cozo::fts_dangling_postings_skipped()` 返回进程内的累计次数。

这类倒排项出现在：仅有全文索引的关系曾被 0.12.0 及更早版本原地更新且此后未重建，或行被批量导入删除。`::reindex <关系>` 可将其清除。

存储格式不变；`mnestic-rocks` 仍为 0.1.13。

## 0.19.3 起

**写入并发时，全文检索不再重扫索引。** BM25 需要每个索引的文档数与词元总数。此前它们只保存在内存中，因此打开数据库后的首次检索、或快照与写入提交重叠的检索，都会重新扫描索引的全部倒排项。在 RocksDB 上 40,000 篇文档时，这类检索中位数为 1,168 毫秒，而预热后为 122 毫秒；扫描开销随索引增长。

- `db.enable_persisted_fts_stats()`（RocksDB）把这些总数存放在索引内：一条基准记录，加上每个写事务一条增量记录。写入方之间不会争用；只读检索按自身快照求和，结果精确且无需扫描。
- `db.seed_fts_stats()` 在不暂停写入的情况下计算基准；`db.fold_fts_stats(min_deltas)` 将增量折叠进基准（需定期调用）；`db.verify_fts_stats()` 与 `db.repair_fts_stats()` 用全量扫描核对并修正。
- 只有在上次正常关闭后没有其他写入时，这些记录才被信任（通过 RocksDB 序列号比较）。崩溃、恢复备份或未启用该功能的引擎写入之后，记录会被忽略，直到重新计算。默认关闭。

另有：Python 治理事务（见 PyPI 说明）。存储格式不变；`mnestic-rocks` 升至 0.1.13。

## 0.19.2 起

**写入更快、带过滤的向量搜索结果完整、不再出现 ANN 孤立行。** 以下为 40,000 行（维度 384）
SQLite 上与 0.19.0 的对比：

- **SQLite 默认使用预写日志（WAL）**（`synchronous = FULL`，已确认的提交在断电后仍然保留），
  每个连接 32 MiB 页缓存、5 秒忙等待超时，新建文件采用 `WITHOUT ROWID` 存储。更新 p50
  从 300 ms 降到 20 ms，删除 p50 从 193 ms 降到 7 ms，混合搜索 p50 从 189 ms 降到 37 ms。已有文件在首次打开时切换为
  WAL，打开期间会出现 `-wal`/`-shm` 附属文件；复制数据库请使用 `::backup`。可用
  `{"journal_mode": "delete"}` 关闭。
- **写入路径不再扫描全文语料：** 打开带全文索引的数据库后的首次写入从 7.8 秒降到 0.03 秒，
  BM25 统计改由首次搜索建立。
- **未变化的字段不再维护索引：** 只改文本时保留 HNSW 条目，只换向量时保留 FTS 倒排记录。
- **带过滤的向量搜索结果完整：** 当通过 `filter:` 的候选少于 `k` 个时，对所有符合条件的行做
  精确评分（上限 200,000 行，超出时发出 `hnsw.filtered_incomplete` 警告）。1.9% 选择率的过滤
  recall@10 从 0.18 提升到 1.0；部分索引仍是最快的方式（0.999，8 ms）。
- **HNSW 孤立顶点防护：** 回退修复不再留下没有入边、任何搜索都无法到达的向量。持续更新下
  没有写入被拒（0.19.0：6,000 次中拒绝 517 次）。
- **Python `mnestic.MnesticError`**（`Exception` 的子类，`args[0]` 不变），提供 `code`、
  `kind`、`retryable` 和 `message` 属性。

存储格式不变；`mnestic-rocks` 仍为 0.1.12。

### 0.19.1 内容

HNSW 修复超出上限时改为回退并记录结构化警告 `hnsw.repair_fallback`，不再让写入失败
（0.19.0 在 10,000 行、十轮更新中拒绝了 3,293 次写入）。回退后难以经 ANN 到达的行仍可通过
精确扫描、键查询和其他索引访问；`::reindex <relation>` 可重建图。

### 0.19.0 内容

0.19.0 新增原生 Rust 受治理多语句事务，并修复 FTS 统计的事务一致性与 HNSW
更新时的连通性问题。

- **受治理事务（仅原生 Rust）：** `db.governed_transaction(write, options)` 返回串行客户端
  和宿主持有的工作器。整个事务共享截止时间、空闲等待上限、语句内存限制与警告刷新；
  任一查询错误都会回滚事务。宿主必须在工作器真正退出后才释放准入名额。取消采用协作式
  检查，可能与提交竞争；宿主需核对不确定的写入结果。Python 等绑定尚未暴露此 API。
- **破坏性变更（结果）：** FTS 分数与 top-k 使用查询事务的倒排记录快照及自身待提交写入
  计算统计值，回滚或失败提交不再泄漏临时统计。请重新检查分数阈值和排名测试；没有保留
  旧错误统计的开关。重叠快照可能重新扫描倒排记录。
- **升级后请先备份，再用 `::reindex <relation>` 重建 0.19 之前的 HNSW 索引**，并与精确
  基础行／向量查询核对结果。新更新会保留经过删除顶点的有向路径；旧断连和缺失反向记录
  需要显式重建。自 0.19.1 起，修复超出局部度数／工作量上限时会回退而不是让写入失败，
  并记录 `hnsw.repair_fallback` 警告。
- `::warnings` 在 memory/SQLite 活跃事务期间也能响应。临时警告
  `parser.string_decoding_changed` 按计划移除，字符串解码不变；旧脚本仍需遵循永久的
  0.18 迁移指导。

存储编码与 `mnestic-rocks` 0.1.12 不变。修复的局部上限不构成总体内存或延迟保证；
过滤 ANN 的候选资格和近似召回限制保持不变。请为索引重建安排维护时间，并按实际
工作负载评估写入成本。两个 0.19 构建之间的专项比较中，RocksDB 写入 p95 增加 3.1%，
SQLite 增加 11.8%，尾延迟受输入种子影响较大；另一个单种子测量窗口中，部分精确扫描
约增加 16%。这些不是 0.18 到 0.19 的对比，也不构成升级成本上限；不承诺普遍提速或
精确 ANN 召回。

完整升级指导见 [`CHANGELOG-FORK.md`](CHANGELOG-FORK.md)。

## 简介

[ 中文文档 | [English](./README.md) ]

Cozo是一个事务型关系型数据库：

* 一个 **可嵌入** 的数据库；
* 一个使用 **Datalog** 作为查询语句的数据库；
* 一个专注于 **图数据、图算法** 的数据库；
* 一个可进行 **历史穿梭** 查询的数据库；
* 一个支持 **高性能、高并发** 的数据库。

### “可嵌入”是什么意思？

如果某个数据库能在不联网的手机上使用，那它大概就是嵌入式的。举例来说，SQLite 是嵌入式的，而 MySQL、Postgres、Oracle 等不是（它们是客户端—服务器（CS）架构的数据库）。

> 如果数据库与你的主程序在同一进程中运行，那么它就是 _嵌入式_ 数据库。与此相对，在使用 _客户端—服务器_ 架构的数据库时，主程序需要通过特定的接口（通常是网络接口）访问数据库，而数据库也可能运行在另一台机器或独立的集群上。嵌入式数据库使用简单，资源占用少，并可以在更广泛的环境中使用。
>
> Cozo 同时也支持以客户端—服务器模式运行。因此，Cozo 是一个 _可嵌入_ 而不是仅仅是 _嵌入式_ 的数据库。在客户端—服务器模式下，Cozo 可以更充分地发挥服务器的性能。

### “图数据”有什么用？

从本质上来说，数据一定是相互关联、自关联的，而这种关联的数学表达便是 _图_ （也叫 _网络_）。只有考虑这些关联，才能更深入地洞察数据背后的逻辑。

> 大多数现有的 _图数据库_ 强制要求按照属性图（property graph）的范式存储数据。与此相对，Cozo 使用传统的关系数据模型。关系数据模型有存储逻辑简单、功能强劲等优点，并且处理图数据也毫无问题。更重要的是，数据的洞察常常需要挖掘隐含的关联，而关系数据模型作为关系 _代数_（relational algebra）可以很好地处理此类问题。比较而言，因为其不构成一个代数，属性图模型仅仅能够将显性的图关系作为图数据处理，可组合性很弱。

### “Datalog”好在哪儿？

Datalog 1977 年便出现了，它可表达所有的 _关系型查询_，而它与 SQL 比起来的优势在于其对 _递归_ 的表达。由于执行逻辑不同，Datalog 对于递归的运行，通常比相应的 SQL 查询更快。Datalog 的可组合性、模块性都很优秀，使用它，你可以逐层、清晰地表达所需的查询。

> 递归对于图查询尤其重要。Cozo 使用的 Datalog 方言 叫做 CozoScript，其允许在一定条件下混合使用聚合查询与递归，从而进一步增强了 Datalog 的表达能力。同时，Cozo内置了图分析中常用的一些算法（如 PageRank 等），调用简单。
>
> 对 Datalog 有进一步了解以后，你会发现 Datalog 的 _规则_ 类似于编程语言中的函数。规则的一大特点是其可组合性：将一个查询分解为多个渐进的规则可使查询更清晰、易维护，且不会有效率上的损失。与此相对的，复杂的 SQL 查询语句通常表达为多层嵌套的“select-from-where”，可读性、可维护性都不高。

### 历史穿梭？

在数据库中，“历史穿梭”的意思是记录数据的一切变化，以允许针对某一时刻的数据进行执行查询，用来窥探历史。

> 在某种意义上，这使数据库成为 _不可变_ 数据库，因为没有数据会被真正删除。
> 
> 每一项额外的功能都有其代价。如果不使用某个功能，理想的状态是不必为这个功能的代价埋单。在 Cozo 中，不是所有数据表都自动支持历史穿梭，这就把是否需要此功能、是否愿意支付代价的选择权交到了用户手里。
> 
> [这个](https://docs.cozodb.org/zh_CN/latest/releases/v0.4.html)关于历史穿梭的小故事可能启发出一些历史穿梭的应用场景。


### “高性能、高并发”，有多高？

我们在一台 2020 年的 Mac Mini 上，使用 RocksDB 持久性存储引擎（Cozo 支持多种存储引擎）做了性能测试：

* 对一个有 160 万行的表进行查询：读、写、改的混合事务性查询可达到每秒 10 万次，而只读查询可达到每秒 25 万次。在此过程中，数据库使用的内存峰值仅为50MB。
* 备份数据的速度为每秒约 100 万行，恢复速度为每秒约 40 万行。备份、恢复的速度不随表单数据增长而变慢。
* 分析查询：扫描一个有 160 万行的表大约需要 1 秒（根据具体查询语句大约有上下 2 倍以内的差异）。查询所需时间与查询所涉及的行数大致成比例，而内存使用主要决定于返回集合的大小。
* 对于一个有 160 万个顶点，3100 万条边的图数据表，“两跳”图查询（如查询某人的朋友的朋友都有谁）可在 1 毫秒内完成。
* Pagerank 算法速度：1 万个顶点，12 万条边：50 毫秒以内；10 个万顶点，170 万条边：1 秒以内；160 万个顶点，3100 万条边：30秒以内。

更多的细节参见[此文](https://docs.cozodb.org/zh_CN/latest/releases/v0.3.html)。

## 学习 Cozo

你得先安装一个数据库才能开始学，对吧？不一定：Cozo 是“嵌入式”的，所以我们直接把它通过 WASM 嵌入到浏览器里了！打开[这个页面](https://www.cozodb.org/wasm-demo/)，然后：

* [Cozo 入门教程](https://docs.cozodb.org/zh_CN/latest/tutorial.html)

当然也可以一步到位：先翻到后面了解如何在熟悉的环境里安装原生 Cozo 数据库，再开始学习。

### 一些示例

通过以下示例，可在正式开始学习之前对 Cozo 的查询先有个感性认识。

假设有个表，名为 `*route`，含有两列，名为 `fr` 和 `to`，其中数据为机场代码（如 `FRA` 是法兰克福机场的代码），且每行数据表示一个飞行航线。

从 `FRA` 可以不转机到达多少个机场：
```
?[count_unique(to)] := *route{fr: 'FRA', to}
```

| count_unique(to) |
|------------------|
| 310              |

从 `FRA` 出发，转机一次，可以到达多少个机场：
```
?[count_unique(to)] := *route{fr: 'FRA', to: stop},
                       *route{fr: stop, to}
```

| count_unique(to) |
|------------------|
| 2222             |

从 `FRA` 出发，转机任意次，可以到达多少个机场：
```
reachable[to] := *route{fr: 'FRA', to}
reachable[to] := reachable[stop], *route{fr: stop, to}
?[count_unique(to)] := reachable[to]
```

| count_unique(to) |
|------------------|
| 3462             |

从 `FRA` 出发，按所需的最少转机次数排序，到达哪两个机场需要最多的转机次数：
```
shortest_paths[to, shortest(path)] := *route{fr: 'FRA', to},
                                      path = ['FRA', to]
shortest_paths[to, shortest(path)] := shortest_paths[stop, prev_path],
                                      *route{fr: stop, to},
                                      path = append(prev_path, to)
?[to, path, p_len] := shortest_paths[to, path], p_len = length(path)

:order -p_len
:limit 2
```

| to  | path                                              | p_len |
|-----|---------------------------------------------------|-------|
| YPO | `["FRA","YYZ","YTS","YMO","YFA","ZKE","YAT","YPO"]` | 8     |
| BVI | `["FRA","AUH","BNE","ISA","BQL","BEU","BVI"]`        | 7     |

`FRA` 和 `YPO` 这两个机场之间最短的路径以及其实际飞行里程是多少：
```
start[] <- [['FRA']]
end[] <- [['YPO]]
?[src, dst, distance, path] <~ ShortestPathDijkstra(*route[], start[], end[])
```

| src | dst | distance | path                                                   |
|-----|-----|----------|--------------------------------------------------------|
| FRA | YPO | 4544.0   | `["FRA","YUL","YVO","YKQ","YMO","YFA","ZKE","YAT","YPO"]` |

当查询语句有错时，Cozo 会提供明确有用的错误信息：
```
?[x, Y] := x = 1, y = x + 1
```

<pre><span style="color: rgb(204, 0, 0);">eval::unbound_symb_in_head</span><span>

  </span><span style="color: rgb(204, 0, 0);">×</span><span> Symbol 'Y' in rule head is unbound
   ╭────
 </span><span style="color: rgba(0, 0, 0, 0.5);">1</span><span> │ ?[x, Y] := x = 1, y = x + 1
   · </span><span style="font-weight: bold; color: rgb(255, 0, 255);">     ─</span><span>
   ╰────
</span><span style="color: rgb(0, 153, 255);">  help: </span><span>Note that symbols occurring only in negated positions are not considered bound
</span></pre>

## 安装 Cozo

建议先学习，再安装。当然反过来我们也不反对。

Cozo 可以安装在一大堆不同的语言与环境中：

> **mnestic** 目前仅发布 Rust crate（[crates.io/mnestic](https://crates.io/crates/mnestic)）和一个 Python 绑定（[PyPI `mnestic`](https://pypi.org/project/mnestic/) — `pip install mnestic`）。下表是上游 CozoDB 的绑定矩阵，此处予以保留仅供参考。

| 语言/环境                                                                                                 | 官方支持的平台                                                                                              | 存储引擎  |
|-------------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------|-------|
| [Python](https://github.com/cozodb/pycozo)（[国内镜像](https://gitee.com/cozodb/pycozo)）                   | Linux (x86_64), Mac (ARM64, x86_64), Windows (x86_64)                                                | MQR   |
| [NodeJS](./cozo-lib-nodejs)                                                                           | Linux (x86_64, ARM64), Mac (ARM64, x86_64), Windows (x86_64)                                         | MQR   |
| [浏览器](./cozo-lib-wasm)                                                                                | 支持[WASM](https://developer.mozilla.org/en-US/docs/WebAssembly#browser_compatibility)的浏览器（较新的浏览器全都支持） | M     |
| [Java (JVM)](https://github.com/cozodb/cozo-lib-java)（[国内镜像](https://gitee.com/cozodb/cozo-lib-java)） | Linux (x86_64, ARM64), Mac (ARM64, x86_64), Windows (x86_64)                                         | MQR   |
| [Clojure (JVM)](https://github.com/cozodb/cozo-clj)（[国内镜像](https://gitee.com/cozodb/cozo-clj)）        | Linux (x86_64, ARM64), Mac (ARM64, x86_64), Windows (x86_64)                                         | MQR   |
| [安卓](https://github.com/cozodb/cozo-lib-android)（[国内镜像](https://gitee.com/cozodb/cozo-lib-android)）   | Android (ARM64, ARMv7, x86_64, x86)                                                                  | MQ    |
| [iOS/macOS (Swift)](./cozo-lib-swift)                                                                 | iOS (ARM64, 模拟器), Mac (ARM64, x86_64)                                                                | MQ    |
| [Rust](https://docs.rs/cozo/)                                                                         | 任何支持`std`的[平台](https://doc.rust-lang.org/nightly/rustc/platform-support.html)（源代码编译）                 | MQRST |
| [Go](https://github.com/cozodb/cozo-lib-go)（[国内镜像](https://gitee.com/cozodb/cozo-lib-go)）             | Linux (x86_64, ARM64), Mac (ARM64, x86_64), Windows (x86_64)                                         | MQR   |
| [C/C++/支持 C FFI 的语言](./cozo-lib-c)                                                                    | Linux (x86_64, ARM64), Mac (ARM64, x86_64), Windows (x86_64)                                         | MQR   |
| [独立的 HTTP 服务](./cozo-bin)                                                                             | Linux (x86_64, ARM64), Mac (ARM64, x86_64), Windows (x86_64)                                         | MQRST |

“存储引擎”列中各个字母的含义：

* M: 基于内存的非持久性存储引擎
* Q: 基于 [SQLite](https://www.sqlite.org/) 的存储引擎
* R: 基于 [RocksDB](http://rocksdb.org/) 的存储引擎
* S: 基于 [Sled](https://github.com/spacejam/sled) 的存储引擎
* T: 基于 [TiKV](https://tikv.org/) 的分布式存储引擎

Cozo 的 [Rust API 文档](https://docs.rs/cozo/)（英文）中有一些额外的关于存储选择的建议。

你也可以尝试为其它平台、语言、引擎自行编译 Cozo。可能需要调整一些代码，但总体来说不难。

### 优化基于 RocksDB 的存储引擎

RocksDB 有五花八门的选项以供用户进行性能调优。但是调优这个问题太复杂了，就连 RocksDB 他们自己也搞不定，所以实际生产中他们用的是强化学习来自动调优。对于 95% 的用户来说，费这个劲根本不值得，尤其是 Cozo “开箱”的设置就已经相当快、足够快了。

如果你坚信你是剩下那 5% 里面的：当你用 RocksDB 引擎创建 CozoDB 实例时，你提供过一个存储数据的目录路径。如果在这个目录里创建一个名为`options`的文件，RocksDB 引擎便会将其解读为 [RocksDB 选项文件](https://github.com/facebook/rocksdb/wiki/RocksDB-Options-File)
并应用其中的设置。如果使用的是独立的 `cozo` 程序，激活此功能时会有一条提示日志。

每次 RocksDB 引擎启动时，存储目录下的 `data/OPTIONS-XXXXXX` 文件会记录当前应用设置。你可以把这个文件拷贝出来，在其基础上修改。如果你不是 RocksDB 的专家，建议只改动那些你大概知道什么意思的数字型选项。设置不当可能会搞乱、搞坏数据库。

## Cozo 的架构

Cozo 数据库有三个上下游部分组成，其中每部分只调用下游部分的接口。

<table>
<tbody>
<tr><td>(<i>用户代码</i>)</td></tr>
<tr><td>语言/环境包装</td></tr>
<tr><td>查询引擎</td></tr>
<tr><td>存储引擎</td></tr>
<tr><td>(<i>操作系统</i>)</td></tr>
</tbody>
</table>

### 存储引擎

在存储引擎这一部分里，Cozo 定义了一个存储接口（Rust 中的 `trait`），这个接口的功能是对二进制数据的键值进行存储及范围扫描。目前这个接口有以下官方实现：

* 基于内存的非持久性存储引擎
* 基于 [SQLite](https://www.sqlite.org/) 的存储引擎
* 基于 [RocksDB](http://rocksdb.org/) 的存储引擎
* 基于 [Sled](https://github.com/spacejam/sled) 的存储引擎
* 基于 [TiKV](https://tikv.org/) 的分布式存储引擎

不是所有的二进制包都包含以上所有引擎。这些引擎中，SQLite 引擎具有特殊地位：Cozo 使用它的文件作为备份文件，用以在不同引擎的 Cozo 之间交换数据。Rust 使用者可以轻松实现自己的引擎（不是说写一个引擎很轻松，这里意思是把现有的引擎接入到 Cozo 里很轻松）。

Cozo 使用 _面向行_ 而非 _面向列_ 的二进制存储格式。在这个格式中，对键的存储通过 [memcomparable](https://github.com/facebook/mysql-5.6/wiki/MyRocks-record-format#memcomparable-format) 的方法将复合键存储为一个字节数组，而直接对这些字节数组按照字节顺序排序就能得到正确的语义排序。这也意味着直接用 SQL 查询在 SQLite 引擎中存储的数据得到的结果看起来像是乱码。实现存储引擎本身的接口并不需要了解这个格式。

### 查询引擎

查询引擎部分实现了以下功能：

* 各种函数、聚合算子、算法的实现
* 表单数据结构的定义（schema）
* 数据库查询事务（transaction）
* 查询语句的编译
* 查询的执行

这部分包含 Cozo 项目的大部分代码。关于查询的执行，文档中[有一整章](https://docs.cozodb.org/zh_CN/latest/execution.html)来详细介绍。

Cozo 的 [Rust API](https://docs.rs/cozo/) 实际上就是查询引擎的公共接口。

### 语言、环境封装

Cozo 的 Rust 以外的所有语言、环境都只是对 Rust API 的进一步封装。例如，在独立服务器（cozo）中，Rust API 被封装为了 HTTP 端点，而在 Cozo-Node 中，同步的Rust API 被封装为基于 JavaScript 运行时的异步 API。

封装 Rust API 不难，如果你想让 Cozo 在其它语言上跑起来可以试试。Rust 有一些现成的库用来与其它语言交互。如果你想用某个语言而没有现成的交互库，我们建议你直接封装 Cozo 的 C 语言 API。官方支持的 Go 库就是这么实现的（通过 cgo）。

## 项目进程

Cozo 一开始预想的功能已经实现得不少了，但是项目仍然年轻得很。欢迎各界朋友使用并提出宝贵意见。

Cozo 1.0 之前的版本不承诺语法、API 的稳定性或存储兼容性。

**实验性（alpha）**：默认关闭的 `cypher` feature 提供**只读 Cypher 查询面**，将 openCypher 子集翻译为 CozoScript（`DbInstance::run_cypher` / `cypher_to_script`，Python `run_cypher`）；Datalog 仍是原生的全功能查询语言。设计与限制见 [`docs/specs/cypher-read.md`](docs/specs/cypher-read.md)。

## 链接

* [项目主页](https://cozodb.org/)
* [文档](https://docs.cozodb.org/en/latest/)
* [主仓库](https://github.com/cozodb/cozo)
* [Rust 文档](https://docs.rs/cozo/)
* [问题追踪](https://github.com/cozodb/cozo/issues)
* [项目讨论](https://github.com/cozodb/cozo/discussions)
* [用户 Reddit](https://www.reddit.com/r/cozodb/)

## 许可证和贡献

Cozo 以 MPL-2.0 或其更高版本授权。如果你有兴趣为该项目贡献代码，请看[这里](CONTRIBUTING.md)。
