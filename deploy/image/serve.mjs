// The image optimizer as an app of a server's own (crates/router/src/images.rs): the runtime starts
// it as it starts any app, and says where to listen.
import { serve } from './index.mjs'

serve(Number(process.env.PORT))
