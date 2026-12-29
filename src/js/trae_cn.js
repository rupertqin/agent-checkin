(async () => {
    const ipc = window.vscode.ipcRenderer;
    const statusResp = await ipc.invoke('vscode:sandbox::main-invoke-fetchCheckinCreditsStatus');
    const sData = statusResp && statusResp.data;
    if (!sData) return { ok: false, error: '获取 TRAE 签到状态为空' };
    const totalPts = (sData.credits || 0) + (sData.extra_credits || 0);
    if (sData.checked_in || sData.did_checked_in) {
        return { ok: true, already_claimed: true, points: totalPts, method: 'L1_VSCODE_IPC' };
    }
    if (!sData.enable) return { ok: false, error: '当前账号未开启签到活动' };
    const claimResp = await ipc.invoke('vscode:sandbox::main-invoke-claimCheckinCredits', 'account_menu');
    const cCode = claimResp && claimResp.data && claimResp.data.code;
    if (claimResp && claimResp.status === 200 && (cCode === 0 || cCode === 9095)) {
        let lottery = null;
        try {
            const lot = await ipc.invoke('vscode:sandbox::main-invoke-getCheckinLottery');
            if (lot && lot.state && lot.state.kind === 'ready' && lot.state.eligible) {
                lottery = await ipc.invoke('vscode:sandbox::main-invoke-participateCheckinLottery', 'account_menu');
            }
        } catch (e) {}
        return { ok: true, already_claimed: cCode === 9095, points: totalPts,
                 lottery: !!lottery, method: 'L1_VSCODE_IPC' };
    }
    return { ok: false, error: (claimResp && claimResp.data && claimResp.data.message) || ('错误码 ' + cCode) };
})()
