import type { AnalyticsProps } from './index.js'

export { track } from './index.js'
export type { AnalyticsProps, BeforeSend, BeforeSendEvent } from './index.js'

/** Loads the script once; page views follow the address, client-side navigations included. */
export declare function Analytics(props: AnalyticsProps): null
export default Analytics
