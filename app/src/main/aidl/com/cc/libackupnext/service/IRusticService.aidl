// IRusticService.aidl
package com.cc.libackupnext.service;

import android.os.SharedMemory;


interface IRusticService {

  /**
   * 注入仓库地址、密码和后端选项（业务命令唯一的凭据来源）。
   *
   * 主进程在每次绑定（含 root 服务重启后的重连）时调一次，初始化成功 / 改密码 /
   * 清配置时再调。Rust 侧留一份类级副本，root 侧 Kotlin 不保存密码；
   * 之后所有业务命令的请求 JSON 都不再带凭据。传空串表示清空凭据。
   *
   * path 既可以是本地文件系统路径，也可以是逻辑仓库标识（remote:<id>:<path>）。
   * options 是 JSON 对象字符串：remote: 前缀由 Rust 侧解释（从 rest_url 换成
   * rest:<url>，URL 由 IRcloneService.ensureServe 临时取回），其余透传给
   * rustic_backend 的 BackendOptions.options；本地传 "{}" 即可。
   */
  void setRepo(String path, String password, String options);

  /**
   * 建库或打开仓库。结构判定由主进程做：先调 [repoLayout]，再决定 forceInit。
   *
   * 凭据只用于本次校验，不写入 Rust 侧全局配置；失败什么都不改。
   *
   * @param forceInit true = 直接建库，false = 只打开（失败原样返回）
   * @return 成功返回空字符串；失败返回含 error / reason 的响应 JSON
   */
  String initRepo(String path, String password, String options, boolean forceInit);

  /**
   * 查五类文件在不在（config / keys / data / index / snapshots）。
   *
   * 只列目录，不打开仓库、不需要密码；「算不算完整」由主进程判定。
   *
   * @param request JSON：{path, options}
   * @return {"ok":true,"config":true,"keys":true,"data":false,...}
   */
  String repoLayout(String request);

  /**
   * 备份一个应用。
   *
   * @param request JSON：{packageName, userId, apk, user, data, timestamp}
   * @param progress 进度区（主进程创建、按 stage 分槽，布局见 progress_slots），可为 null
   * @return 成功返回空字符串；失败返回具体错误信息
   */
  String backup(String request, in SharedMemory progress);

  /**
   * 按 label 前缀（包名）查询快照。
   *
   * @param request JSON：{package_name}
   * @return JSON：{ok, snapshots:[{id,label,tags,time,description}], error}
   */
  String listSnapshots(String request);
  /** 每个包的备份概况（次数 + 最近一次备份），响应大小只跟应用数量有关。 */
  String overview(String request);
  /** 清理「备份已删光、图标快照还留着」的孤儿图标，返回清理数量。 */
  String cleanOrphanIcons(String request);

  /**
   * 修改一批快照的备注。
   *
   * @param request JSON：{ids:[...], description:"..."|null}
   * @return 成功返回空字符串；失败返回具体错误信息
   */
  String updateDescription(String request);

  /**
   * 锁定 / 解锁一批快照：写快照自带的 `delete: never` 字段。
   * 改完快照 id 会变，调用方要重读列表。
   *
   * @param request JSON：{ids:[...], locked:true|false}
   */
  String setSnapshotLock(String request);

   /**
   * 把单个快照恢复到指定目录（导出图标这类小文件用）。
   *
   * @param request JSON：{id, dest}
   * @return 成功返回空字符串；失败返回原因
   */
  String exportSnapshot(String request);

  /**
   * 删除一批快照。
   *
   * @param request JSON：{ids:[...]}
   */
  String deleteSnapshots(String request);

  /**
   * 回收仓库空间（prune）：删掉没人引用的 pack。
   *
   * @param request 空请求 "{}"
   * @param progress 进度区（stage 是各阶段名，见 PruneStage），可为 null
   * @return 成功返回空字符串；失败返回具体错误信息
   */
  String prune(String request, in SharedMemory progress);

  /**
   * 只算不删：估算整理仓库能回收多少空间。
   *
   * @param request 空请求 "{}"
   * @return JSON：{ok:true, bytes:可回收字节数} 或 {ok:false, error:"..."}
   */
  String pruneEstimate(String request);

  /**
   * 恢复一批快照。
   *
   * @param request JSON：{userId, packageName, items:[{kind, id}]}
   * @param progress 进度区，可为 null
   */
  String restoreSnapshots(String request, in SharedMemory progress);

  /**
   * 预热仓库索引：把索引读进内存，让后面那次恢复不用再等（实测省 1.6 秒）。
   * 失败不影响正确性 —— 真恢复时会自己读一遍。
   *
   * @param request 空请求 "{}"
   * @return 成功返回空字符串；失败返回含 error / reason 的响应 JSON
   */
  String warmUp(String request);

  /**
   * 系统数据（Wi-Fi / 联系人 / 通话记录）各有多少条，列表页副标题用。
   *
   * @return JSON：{ok:true, counts:{wifi:12, contacts:123, ...}}；读不到的类型不出现在 counts 里
   */
  String systemDataCounts();

}
