const { invoke } = window.__TAURI__.core;

let outputEl;

async function pingKernel() {
  outputEl.textContent = "calling kernel...";
  try {
    const result = await invoke("kernel_rpc", {
      method: "initialize",
      params: {},
    });
    outputEl.textContent = `kernel OK: ${JSON.stringify(result, null, 2)}`;
  } catch (error) {
    outputEl.textContent = `kernel FAILED: ${error}`;
  }
}

window.addEventListener("DOMContentLoaded", () => {
  outputEl = document.querySelector("#kernel-output");
  document
    .querySelector("#ping-form")
    .addEventListener("submit", (event) => {
      event.preventDefault();
      pingKernel();
    });
});
