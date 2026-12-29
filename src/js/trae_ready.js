(async () => {
    try {
        const r = await window.vscode.ipcRenderer.invoke('vscode:sandbox::main-invoke-fetchCheckinCreditsStatus');
        return !!(r && r.data);
    } catch (e) {
        return false;
    }
})()
