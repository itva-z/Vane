/**
 * 国家/地区代码与 IP 网络类型的展示辅助。
 *
 * 不内置国家名映射表：Intl.DisplayNames 由 WebView2 自带（ICU 数据），
 * 既覆盖全部 ISO 3166-1 地区，也不会随新增地区而过时。
 */
const displayNames = (() => {
  try {
    // short：香港/澳门不拉长成「中国香港特别行政区」，紧凑标签里更合用。
    return new Intl.DisplayNames(["zh-CN"], { type: "region", style: "short" });
  } catch {
    return null;
  }
})();

/** ISO 3166-1 alpha-2 → 中文地区名；代码缺失或非法时返回 null。 */
export function regionName(code: string | null | undefined): string | null {
  const upper = (code ?? "").trim().toUpperCase();
  if (!/^[A-Z]{2}$/.test(upper)) return null;
  const name = displayNames?.of(upper);
  // ICU 遇到未知代码会原样返回代码本身：这种情况按「没有名字」处理。
  return name && name !== upper ? name : null;
}

/**
 * 网络类型的中文短标签（用于 `[新加坡 机房IP]` 这类紧凑展示）。
 *
 * 类型由后端向 ip-api 查询后给出（datacenter / mobile / proxy / residential），
 * 前端只负责翻译——不在本地维护机房 ASN 表或关键词，那些数据会过期。
 */
export function networkKindLabel(kind: string | null | undefined): string {
  switch (kind) {
    case "datacenter":
      return "机房IP";
    case "mobile":
      return "移动网络";
    case "proxy":
      return "代理IP";
    case "residential":
      // ip-api 的 hosting=false 只能证明「不是机房」；可能是家宽、也可能
      // 是企业/政府专线，所以两个说法并列，具体看悬停里的 ISP。
      return "住宅/宽带IP";
    default:
      return "";
  }
}
