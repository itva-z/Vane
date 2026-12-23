// 错误展示口径（实施方案 §4.6 反馈分层）。
//
// 一个后端错误在界面上只该有一种说法：标题按错误码归类，
// 消息与建议直接用后端给的 hint——不要在前端再编一套猜测。
import type { CommandError } from "../api";

export interface ErrorView extends CommandError {
  /** 短标题，用于错误条/弹窗的抬头。 */
  title: string;
}

const TITLES: Record<string, string> = {
  PROXY_START_FAILED: "连接失败",
  PROXY_STOP_FAILED: "断开失败",
  PROXY_NOT_RUNNING: "代理未运行",
  KERNEL_MISSING: "内核缺失",
  KERNEL_CONFIG_INVALID: "内核配置无效",
  KERNEL_CRASH_LOOP: "内核反复退出",
  KERNEL_UPDATE_FAILED: "内核更新失败",
  KERNEL_UPDATE_BLOCKED: "内核正在使用",
  PORT_IN_USE: "端口被占用",
  KEYRING_UNAVAILABLE: "凭据管理器不可用",
  CREDENTIAL_MISSING: "线路凭据缺失",
  NO_USABLE_NODE: "没有可用线路",
  NODE_NOT_FOUND: "线路不存在",
  SUBSCRIPTION_NOT_FOUND: "订阅不存在",
  SUBSCRIPTION_FETCH_FAILED: "订阅下载失败",
  SUBSCRIPTION_PARSE_FAILED: "订阅格式不支持",
  IMPORT_PARSE_FAILED: "没有解析出线路",
  IMPORT_SAVE_FAILED: "线路保存失败",
  INVALID_INPUT: "输入不合法",
  SYSTEM_PROXY_FAILED: "系统代理设置失败",
  TUN_UAC_DENIED: "未获得管理员授权",
  TUN_NOT_READY: "虚拟网卡未就绪",
  BACKUP_FAILED: "备份失败",
  BACKUP_BUSY: "代理运行中",
  RESTORE_FAILED: "恢复失败",
  RESTORE_BUSY: "代理运行中",
  INTERNAL: "操作失败",
  LEGACY_ERROR: "操作失败",
};

export function errorView(error: CommandError): ErrorView {
  return {
    ...error,
    title: TITLES[error.code] ?? "操作失败",
  };
}
