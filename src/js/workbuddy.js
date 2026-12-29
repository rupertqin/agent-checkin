(async () => {
    const getUsage = async () => {
        try {
            return await window.__wbInvoke('auth:getAccountUsage');
        } catch (e) { return null; }
    };
    const status = await window.__wbInvoke('auth:getCheckinStatus');
    if (!status) return { ok: false, error: '获取签到状态为空' };
    if (status.today_checked_in) {
        const u = await getUsage();
        return { ok: true, already_claimed: true, points: status.today_credit || status.daily_credit || 100,
                 streak_days: status.streak_days || 0, remaining: u && u.usageLeft, method: 'L1_WB_IPC' };
    }
    const claim = await window.__wbInvoke('auth:claimDailyCheckin');
    if (claim && (claim.credit || claim.streak_days)) {
        await new Promise(r => setTimeout(r, 400));
        const u = await getUsage();
        return { ok: true, already_claimed: false, points: claim.credit || status.today_credit || 100,
                 streak_days: claim.streak_days || (status.streak_days + 1), remaining: u && u.usageLeft, method: 'L1_WB_IPC' };
    }
    return { ok: false, error: (claim && claim.msg) || '签到返回异常' };
})()
