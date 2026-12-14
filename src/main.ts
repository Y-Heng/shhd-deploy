/** 前端入口：独立终端弹出窗走 TermPopout，否则进主界面 */

import { createApp, h } from "vue";
import ElementPlus from "element-plus";
import zhCn from "element-plus/es/locale/lang/zh-cn";
import "element-plus/dist/index.css";
import "element-plus/theme-chalk/dark/css-vars.css";
import "./styles/theme.css";
import App from "./App.vue";
import TermPopout from "./views/TermPopout.vue";
import { parsePopoutHash } from "./sshTerminal";
import { initAppearance } from "./composables/useAppearance";
import RzUploadDialog from "./components/RzUploadDialog.vue";
import { rzUploadRequest } from "./rzUploadPicker";

initAppearance();

const popout = parsePopoutHash();
const app = createApp({
  setup: () => () => {
    const request = rzUploadRequest.value;
    return [
      popout ? h(TermPopout, popout) : h(App),
      request ? h(RzUploadDialog, { key: request.id, request }) : null,
    ];
  },
});
app.use(ElementPlus, { locale: zhCn });
app.mount("#app");
