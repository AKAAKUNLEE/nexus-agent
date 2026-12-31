import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// Tauri 自定义协议需要相对路径资源；dev 端口固定 1420（壳网关 dev 端口 17624
// 的代理目标见 server.proxy——纯浏览器 dev 无注入时的回退通道）。
export default defineConfig({
  plugins: [react()],
  base: "./",
  server: {
    port: 1420,
    strictPort: true,
    proxy: {
      "/rpc": "http://127.0.0.1:17624",
      "/state": "http://127.0.0.1:17624",
      "/healthz": "http://127.0.0.1:17624",
    },
  },
});