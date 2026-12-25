import type { AnalyticsProps } from './index.js'

export { track } from './index.js'
export type { AnalyticsProps, BeforeSend, BeforeSendEvent } from './index.js'

/** Loads the script once, in the browser; page views follow the address. */
export declare function injectAnalytics(props?: AnalyticsProps): void
