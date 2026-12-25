import type { DefineComponent } from 'vue'
import type { AnalyticsProps } from './index.js'

export { track } from './index.js'
export type { AnalyticsProps, BeforeSend, BeforeSendEvent } from './index.js'

/** Loads the script once; page views follow the address, client-side navigations included. */
export declare const Analytics: DefineComponent<AnalyticsProps>
export default Analytics
