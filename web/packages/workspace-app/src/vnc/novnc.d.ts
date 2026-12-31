declare module "@novnc/novnc" {
  import type { VncRfbConstructor } from "./loader";
  const RFB: VncRfbConstructor;
  export default RFB;
}
