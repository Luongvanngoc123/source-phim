import { useCallback, useEffect, useRef, useState } from "react";
import type { ReactNode, ReactElement } from "react";
import Link from "next/link";
import { useRouter } from "next/router";
import { useForm } from "react-hook-form";
import type { UseFormRegisterReturn } from "react-hook-form";
import { toast } from "react-hot-toast";
import clsx from "clsx";
import { useAuth } from "@/context/AuthContext";
import {
  accountErrorMessage,
  changePassword,
  createRpcToken,
  currentUser,
  discordAuthUrl,
  formatWatchClock,
  getDiscordStatus,
  getMyPresence,
  revokeRpcToken,
  unlinkDiscord,
  updateProfile,
} from "@/lib/account";
import type { DiscordStatus, PresenceResponse } from "@/lib/account";
import { paths } from "@/lib/paths";
import { isDiscordActivity } from "@/lib/discordActivity";
import { isAnimoraApp } from "@/lib/nativeApp";

interface ProfileFields {
  display_name: string;
}

interface PasswordFields {
  current_password: string;
  new_password: string;
  confirmation: string;
}

function discordCallbackErrorMessage(code: string): string {
  switch (code) {
    case "not_configured":
      return "Đăng nhập Discord chưa được cấu hình trên máy chủ.";
    case "already_linked":
      return "Tài khoản Discord này đã được liên kết với tài khoản khác.";
    case "access_denied":
      return "Bạn đã hủy ủy quyền kết nối Discord.";
    case "invalid_state":
      return "Phiên xác thực Discord không hợp lệ hoặc đã hết hạn. Vui lòng thử lại.";
    case "unauthenticated":
      return "Vui lòng đăng nhập trước khi liên kết tài khoản Discord.";
    case "token_exchange_failed":
    case "profile_fetch_failed":
    case "oauth_failed":
      return "Không thể xác thực với Discord. Vui lòng thử lại sau.";
    default:
      return "Không thể kết nối Discord. Vui lòng thử lại.";
  }
}

export default function AccountPage(): ReactElement {
  const router = useRouter();
  const { user, loading, openAuth, setUser, logout } = useAuth();
  const [profileBusy, setProfileBusy] = useState(false);
  const [passwordBusy, setPasswordBusy] = useState(false);
  const [discordStatus, setDiscordStatus] = useState<DiscordStatus | null>(null);
  const [presenceData, setPresenceData] = useState<PresenceResponse | null>(null);
  const [presenceRefreshing, setPresenceRefreshing] = useState(false);
  const [unlinkBusy, setUnlinkBusy] = useState(false);
  const [rpcBusy, setRpcBusy] = useState(false);
  const [freshRpcToken, setFreshRpcToken] = useState<string | null>(null);
  const [avatarError, setAvatarError] = useState(false);
  const [posterError, setPosterError] = useState(false);
  const handledQueryRef = useRef<string | null>(null);

  const profile = useForm<ProfileFields>({
    defaultValues: { display_name: user?.display_name ?? "" },
  });
  const password = useForm<PasswordFields>();

  useEffect(() => {
    if (!router.isReady) return;
    const discordQuery =
      typeof router.query.discord === "string" ? router.query.discord : undefined;
    const discordError =
      typeof router.query.discord_error === "string" ? router.query.discord_error : undefined;
    if (!discordQuery && !discordError) return;

    const signature = `${discordQuery ?? ""}|${discordError ?? ""}`;
    if (handledQueryRef.current === signature) return;
    handledQueryRef.current = signature;

    if (discordQuery === "linked") {
      toast.success("Đã liên kết tài khoản Discord thành công.");
      void currentUser()
        .then((fresh) => setUser(fresh))
        .catch(() => undefined);
    } else if (discordQuery === "login") {
      toast.success("Đăng nhập bằng Discord thành công.");
    } else if (discordError) {
      toast.error(discordCallbackErrorMessage(discordError));
    }

    void router.replace(paths.account, undefined, { shallow: true });
  }, [router, router.isReady, router.query.discord, router.query.discord_error, setUser]);

  useEffect(() => {
    if (user) profile.reset({ display_name: user.display_name });
  }, [profile, user?.id]);

  useEffect(() => {
    setAvatarError(false);
  }, [user?.discord?.avatar]);

  useEffect(() => {
    setPosterError(false);
  }, [presenceData?.presence?.film_poster]);

  const refreshPresence = useCallback(async () => {
    setPresenceRefreshing(true);
    try {
      const result = await getMyPresence();
      setPresenceData(result);
    } catch {
      // Keep existing state on transient errors.
    } finally {
      setPresenceRefreshing(false);
    }
  }, []);

  useEffect(() => {
    if (!user) {
      setPresenceData(null);
      setFreshRpcToken(null);
      return undefined;
    }
    let active = true;
    void getDiscordStatus()
      .then((status) => {
        if (active) setDiscordStatus(status);
      })
      .catch(() => {
        if (active) setDiscordStatus({ enabled: false, client_id: null });
      });
    const loadPresence = async () => {
      try {
        const result = await getMyPresence();
        if (active) setPresenceData(result);
      } catch {
        // Non-blocking on initial/background refresh.
      }
    };
    void loadPresence();
    const interval = setInterval(() => {
      void loadPresence();
    }, 15000);
    return () => {
      active = false;
      clearInterval(interval);
    };
  }, [user?.id]);

  if (loading)
    return (
      <AccountShell>
        <p className="text-gray-300">Đang tải...</p>
      </AccountShell>
    );
  if (!user) {
    return (
      <AccountShell>
        <p className="text-gray-300">Đăng nhập để quản lý tài khoản của bạn.</p>
        <button
          type="button"
          onClick={() => openAuth("login")}
          className="bg-primary text-black px-5 py-3 rounded-lg text-sm font-semibold mt-5"
        >
          Đăng nhập
        </button>
      </AccountShell>
    );
  }

  const saveProfile = async (fields: ProfileFields) => {
    setProfileBusy(true);
    try {
      const nextUser = await updateProfile(fields.display_name.trim());
      setUser(nextUser);
      toast.success("Đã cập nhật tên hiển thị.");
    } catch (error: unknown) {
      toast.error(accountErrorMessage(error));
    } finally {
      setProfileBusy(false);
    }
  };

  const savePassword = async (fields: PasswordFields) => {
    setPasswordBusy(true);
    const hadPassword = user.has_password;
    try {
      await changePassword(hadPassword ? fields.current_password : "", fields.new_password);
      password.reset();
      if (!hadPassword) {
        setUser({ ...user, has_password: true });
      }
      toast.success(hadPassword ? "Đã đổi mật khẩu." : "Đã đặt mật khẩu thành công.");
    } catch (error: unknown) {
      toast.error(accountErrorMessage(error));
    } finally {
      setPasswordBusy(false);
    }
  };

  const handleUnlinkDiscord = async () => {
    setUnlinkBusy(true);
    try {
      const nextUser = await unlinkDiscord();
      setUser(nextUser);
      toast.success("Đã hủy liên kết tài khoản Discord.");
    } catch (error: unknown) {
      toast.error(accountErrorMessage(error));
    } finally {
      setUnlinkBusy(false);
    }
  };

  const handleCreateRpcToken = async () => {
    setRpcBusy(true);
    try {
      const token = await createRpcToken();
      setFreshRpcToken(token);
      setUser({ ...user, has_rpc_token: true });
      toast.success("Đã tạo mã kết nối RPC mới.");
    } catch (error: unknown) {
      toast.error(accountErrorMessage(error));
    } finally {
      setRpcBusy(false);
    }
  };

  const handleRevokeRpcToken = async () => {
    setRpcBusy(true);
    try {
      await revokeRpcToken();
      setFreshRpcToken(null);
      setUser({ ...user, has_rpc_token: false });
      toast.success("Đã thu hồi mã kết nối RPC.");
    } catch (error: unknown) {
      toast.error(accountErrorMessage(error));
    } finally {
      setRpcBusy(false);
    }
  };

  const copyText = async (value: string, label: string) => {
    try {
      await navigator.clipboard.writeText(value);
      toast.success(`Đã sao chép ${label}.`);
    } catch {
      toast.error("Không thể sao chép tự động. Vui lòng sao chép thủ công.");
    }
  };

  const initial = user.display_name.trim().charAt(0).toUpperCase() || "A";
  const discordAvatar = user.discord?.avatar && !avatarError ? user.discord.avatar : null;
  const presence = presenceData?.presence ?? null;
  const progressPercent =
    presence && presence.duration > 0
      ? Math.min(100, Math.max(0, (presence.position / presence.duration) * 100))
      : 0;
  const origin =
    typeof window !== "undefined" ? window.location.origin : "https://animora.local";
  const resolvedClientId =
    discordStatus?.client_id ?? presenceData?.discord_client_id ?? "<DISCORD_CLIENT_ID>";
  const rpcCommand = freshRpcToken
    ? `animora_rpc.exe --server ${origin} --token ${freshRpcToken} --client-id ${resolvedClientId} --init`
    : "";
  const rpcSetupUrl = freshRpcToken
    ? `animora-rpc://setup?server=${encodeURIComponent(origin)}&token=${freshRpcToken}`
    : "";
  const showRpcBridge = !isDiscordActivity();
  // The Windows download and the animora-rpc:// link mean nothing inside the Android app.
  const showWindowsRpc = !isAnimoraApp();

  return (
    <AccountShell>
      <div className="flex items-center gap-4">
        {discordAvatar ? (
          <img
            src={discordAvatar}
            alt={user.display_name}
            onError={() => setAvatarError(true)}
            className="h-14 w-14 rounded-full border-2 border-white/80 object-cover bg-[#1E2545]"
          />
        ) : (
          <span className="inline-flex h-14 w-14 items-center justify-center rounded-full border-2 border-white/80 bg-primary text-xl font-semibold text-black">
            {initial}
          </span>
        )}
        <div className="min-w-0">
          <h1 className="text-white text-2xl font-semibold truncate">{user.display_name}</h1>
          <div className="mt-1 flex flex-wrap items-center gap-2 text-sm text-gray-400">
            <span>@{user.username}</span>
            {user.discord && (
              <span className="inline-flex items-center gap-1.5 rounded-full bg-[#5865F2]/20 px-2.5 py-0.5 text-xs font-medium text-[#A5B4FC]">
                <i className="fa-brands fa-discord" aria-hidden="true" />
                <span>@{user.discord.username}</span>
              </span>
            )}
          </div>
        </div>
      </div>

      <div className="mt-10 max-w-2xl rounded-xl border border-white/10 bg-[#1E2545]/60 p-6">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-2.5">
            <i className="fa-brands fa-discord text-xl text-[#5865F2]" aria-hidden="true" />
            <h2 className="text-white text-lg font-medium">
              Thẻ trạng thái đang xem &amp; Discord
            </h2>
          </div>
          <button
            type="button"
            onClick={() => void refreshPresence()}
            disabled={presenceRefreshing}
            className="inline-flex items-center gap-1.5 rounded-md border border-white/15 px-3 py-1.5 text-xs text-gray-200 transition-colors hover:border-white/40 hover:text-white disabled:opacity-60"
          >
            <i
              className={clsx("fa-solid fa-rotate", presenceRefreshing && "animate-spin")}
              aria-hidden="true"
            />
            <span>Làm mới</span>
          </button>
        </div>

        {/* Live Discord Rich Presence Preview Card */}
        <div className="mt-5 rounded-xl border border-white/10 bg-[#111214] p-4 shadow-lg">
          <div className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-2 text-[11px] font-bold uppercase tracking-wider text-gray-300">
              <span
                className={clsx(
                  "inline-block h-2.5 w-2.5 rounded-full",
                  presence
                    ? presence.playing
                      ? "bg-emerald-400 animate-pulse"
                      : "bg-amber-400"
                    : "bg-gray-500",
                )}
              />
              <span>ĐANG XEM ANIMORA</span>
            </div>
            {presence && (
              <span
                className={clsx(
                  "rounded px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide",
                  presence.playing
                    ? "bg-emerald-500/15 text-emerald-300"
                    : "bg-amber-500/15 text-amber-300",
                )}
              >
                {presence.playing ? "Đang phát" : "Tạm dừng"}
              </span>
            )}
          </div>

          {presence ? (
            <div className="mt-3.5 flex items-center gap-4">
              <div className="relative h-20 w-16 shrink-0 overflow-hidden rounded-lg bg-[#1E1F22] border border-white/10">
                {presence.film_poster && !posterError ? (
                  <img
                    src={presence.film_poster}
                    alt={presence.film_title}
                    onError={() => setPosterError(true)}
                    className="h-full w-full object-cover"
                  />
                ) : (
                  <div className="flex h-full w-full items-center justify-center text-gray-500">
                    <i className="fa-solid fa-film text-lg" aria-hidden="true" />
                  </div>
                )}
              </div>
              <div className="min-w-0 flex-1">
                <Link
                  href={paths.watch(presence.film_id, presence.episode_slug)}
                  className="block truncate text-sm font-semibold text-white hover:text-primary transition-colors"
                >
                  {presence.film_title}
                </Link>
                <p className="mt-0.5 truncate text-xs text-gray-300">{presence.episode_name}</p>
                <div className="mt-3">
                  <div className="h-1.5 w-full overflow-hidden rounded-full bg-white/10">
                    <div
                      className={clsx(
                        "h-full rounded-full transition-all duration-300",
                        presence.playing ? "bg-[#5865F2]" : "bg-amber-400",
                      )}
                      style={{ width: `${progressPercent}%` }}
                    />
                  </div>
                  <div className="mt-1.5 flex items-center justify-between text-[11px] tabular-nums text-gray-400">
                    <span>{formatWatchClock(presence.position)}</span>
                    <span>
                      {presence.duration > 0 ? formatWatchClock(presence.duration) : "--:--"}
                    </span>
                  </div>
                </div>
              </div>
            </div>
          ) : (
            <div className="mt-3.5 flex items-center gap-3 rounded-lg bg-[#1E1F22] px-4 py-4 text-xs text-gray-400">
              <i className="fa-solid fa-tv text-base text-gray-500" aria-hidden="true" />
              <span>
                Chưa phát tập nào — mở một tập phim để hiển thị trạng thái trực tiếp.
              </span>
            </div>
          )}
        </div>

        {/* Discord Account Linking */}
        <div className="mt-6 border-t border-white/10 pt-5">
          <h3 className="text-sm font-semibold text-white">Liên kết tài khoản Discord</h3>
          {user.discord ? (
            <div className="mt-3 flex flex-wrap items-center justify-between gap-4 rounded-lg border border-white/10 bg-[#111214]/60 p-3.5">
              <div className="flex items-center gap-3 min-w-0">
                {discordAvatar ? (
                  <img
                    src={discordAvatar}
                    alt={user.discord.username}
                    onError={() => setAvatarError(true)}
                    className="h-10 w-10 shrink-0 rounded-full object-cover"
                  />
                ) : (
                  <span className="inline-flex h-10 w-10 shrink-0 items-center justify-center rounded-full bg-[#5865F2] text-white">
                    <i className="fa-brands fa-discord" aria-hidden="true" />
                  </span>
                )}
                <div className="min-w-0">
                  <p className="truncate text-sm font-medium text-white">
                    @{user.discord.username}
                  </p>
                  <p className="truncate text-xs text-gray-400">ID: {user.discord.id}</p>
                </div>
              </div>
              <button
                type="button"
                onClick={() => void handleUnlinkDiscord()}
                disabled={!user.has_password || unlinkBusy}
                title={
                  !user.has_password
                    ? "Hãy đặt mật khẩu trước khi hủy liên kết Discord."
                    : undefined
                }
                className="rounded-lg border border-red-500/40 px-3.5 py-2 text-xs font-semibold text-red-300 transition-colors hover:bg-red-500/15 disabled:cursor-not-allowed disabled:opacity-50"
              >
                {unlinkBusy ? "Đang hủy..." : "Hủy liên kết"}
              </button>
            </div>
          ) : (
            <div className="mt-3 flex flex-wrap items-center justify-between gap-3">
              <p className="text-xs text-gray-300">
                Đăng nhập Discord để liên kết tài khoản, đồng bộ ảnh đại diện và đăng nhập nhanh.
              </p>
              {discordStatus?.enabled ? (
                <a
                  href={discordAuthUrl("link", paths.account)}
                  className="inline-flex items-center gap-2 rounded-lg bg-[#5865F2] px-4 py-2.5 text-xs font-semibold text-white transition-colors hover:bg-[#4752C4]"
                >
                  <i className="fa-brands fa-discord text-sm" aria-hidden="true" />
                  <span>Đăng nhập Discord</span>
                </a>
              ) : (
                <button
                  type="button"
                  disabled
                  title={
                    discordStatus === null
                      ? "Đang kiểm tra cấu hình Discord..."
                      : "Máy chủ chưa có DISCORD_CLIENT_ID và DISCORD_CLIENT_SECRET"
                  }
                  className="inline-flex cursor-not-allowed items-center gap-2 rounded-lg bg-[#5865F2] px-4 py-2.5 text-xs font-semibold text-white opacity-50"
                >
                  <i className="fa-brands fa-discord text-sm" aria-hidden="true" />
                  <span>Đăng nhập Discord</span>
                </button>
              )}
              {discordStatus && !discordStatus.enabled && (
                <p className="w-full text-xs text-gray-500">
                  Nút hoạt động khi máy chủ có DISCORD_CLIENT_ID và DISCORD_CLIENT_SECRET.
                </p>
              )}
            </div>
          )}
          {user.discord && !user.has_password && (
            <p className="mt-2 text-xs text-amber-300/90">
              Hãy đặt mật khẩu ở mục bên dưới trước khi hủy liên kết Discord để không mất quyền
              truy cập tài khoản.
            </p>
          )}
        </div>

        {/* Discord Desktop RPC Bridge (custom schemes and downloads do not work inside the Activity) */}
        {showRpcBridge && (
        <div id="discord-desktop" className="mt-6 scroll-mt-24 border-t border-white/10 pt-5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="text-sm font-semibold text-white">Cầu nối Discord Desktop</h3>
            {user.has_rpc_token && (
              <span className="inline-flex items-center gap-1.5 rounded-full bg-emerald-500/15 px-2.5 py-0.5 text-[11px] font-medium text-emerald-300">
                <span className="h-1.5 w-1.5 rounded-full bg-emerald-400" />
                Đã kích hoạt mã RPC
              </span>
            )}
          </div>
          <p className="mt-1.5 text-xs leading-relaxed text-gray-300">
            Để trạng thái đang xem hiện trực tiếp lên ứng dụng Discord Desktop giống lúc đang chơi
            game, tải Animora RPC về máy tính, mở một lần, rồi tạo mã kết nối bên dưới và bấm
            &quot;Kết nối máy tính này&quot;.
          </p>
          {showWindowsRpc && (
            <div className="mt-3.5">
              <a
                href="/downloads/animora_rpc.exe"
                download
                className="inline-flex items-center gap-2 rounded-lg border border-white/20 bg-white/5 px-4 py-2.5 text-xs font-semibold text-white transition-colors hover:bg-white/10"
              >
                <i className="fa-brands fa-windows text-[12px]" aria-hidden="true" />
                <span>Tải Animora RPC cho Windows</span>
              </a>
              <p className="mt-1.5 text-[11px] leading-relaxed text-gray-400">
                Chạy nền, hiện biểu tượng ở khay hệ thống, tự khởi động cùng Windows. Xem trên điện
                thoại vẫn hiện lên Discord khi máy tính đang bật.
              </p>
            </div>
          )}
          {showWindowsRpc && (
            <div className="mt-3.5">
              <a
                href="/downloads/animora.apk"
                download
                className="inline-flex items-center gap-2 rounded-lg border border-white/20 bg-white/5 px-4 py-2.5 text-xs font-semibold text-white transition-colors hover:bg-white/10"
              >
                <i className="fa-brands fa-android text-[12px]" aria-hidden="true" />
                <span>Tải ứng dụng Animora cho Android</span>
              </a>
              <p className="mt-1.5 text-[11px] leading-relaxed text-gray-400">
                Giao diện như trang web, trình phát gốc mượt hơn, xem dạng cửa sổ nổi. Cần cho phép
                cài ứng dụng từ nguồn này khi Android hỏi.
              </p>
            </div>
          )}
          <div className="mt-3.5 flex flex-wrap items-center gap-2.5">
            <button
              type="button"
              onClick={() => void handleCreateRpcToken()}
              disabled={rpcBusy}
              className="inline-flex items-center gap-2 rounded-lg bg-[#5865F2] px-4 py-2.5 text-xs font-semibold text-white transition-colors hover:bg-[#4752C4] disabled:opacity-60"
            >
              <i className="fa-solid fa-key text-[11px]" aria-hidden="true" />
              <span>
                {rpcBusy
                  ? "Đang xử lý..."
                  : user.has_rpc_token
                    ? "Tạo lại mã RPC"
                    : "Tạo mã kết nối RPC"}
              </span>
            </button>
            {user.has_rpc_token && (
              <button
                type="button"
                onClick={() => void handleRevokeRpcToken()}
                disabled={rpcBusy}
                className="rounded-lg border border-white/20 px-3.5 py-2.5 text-xs font-semibold text-gray-200 transition-colors hover:border-red-400/60 hover:text-red-300 disabled:opacity-60"
              >
                Thu hồi mã
              </button>
            )}
          </div>

          {freshRpcToken && (
            <div className="mt-4 rounded-lg border border-[#5865F2]/40 bg-[#111214] p-4">
              {showWindowsRpc && (
                <>
                  <a
                    href={rpcSetupUrl}
                    className="inline-flex items-center gap-2 rounded-lg bg-[#5865F2] px-4 py-2.5 text-xs font-semibold text-white transition-colors hover:bg-[#4752C4]"
                  >
                    <i className="fa-solid fa-desktop text-[11px]" aria-hidden="true" />
                    <span>Kết nối máy tính này</span>
                  </a>
                  <p className="mt-1.5 text-[11px] text-gray-400">
                    Cần đã tải và mở Animora RPC một lần trên máy.
                  </p>
                </>
              )}
              <p className={clsx("text-xs font-medium text-amber-300", showWindowsRpc && "mt-3")}>
                Mã kết nối này chỉ hiển thị một lần — hãy sao chép và lưu lại ngay.
              </p>
              <details className="mt-3">
                <summary className="cursor-pointer text-xs font-medium text-gray-300 hover:text-white">
                  Cách thủ công
                </summary>
                <div className="mt-3">
                  <span className="block text-[11px] font-medium uppercase tracking-wide text-gray-400">
                    Mã kết nối RPC
                  </span>
                  <div className="mt-1.5 flex items-center gap-2">
                    <code className="flex-1 overflow-x-auto rounded bg-[#1E1F22] px-3 py-2 text-xs text-emerald-300">
                      {freshRpcToken}
                    </code>
                    <button
                      type="button"
                      onClick={() => void copyText(freshRpcToken, "mã RPC")}
                      className="shrink-0 rounded-md border border-white/15 bg-white/5 px-3 py-2 text-xs font-medium text-white hover:bg-white/10"
                    >
                      Sao chép
                    </button>
                  </div>
                </div>
                <div className="mt-3">
                  <span className="block text-[11px] font-medium uppercase tracking-wide text-gray-400">
                    Lệnh khởi tạo nhanh
                  </span>
                  <div className="mt-1.5 flex items-center gap-2">
                    <code className="flex-1 overflow-x-auto whitespace-nowrap rounded bg-[#1E1F22] px-3 py-2 text-xs text-gray-200">
                      {rpcCommand}
                    </code>
                    <button
                      type="button"
                      onClick={() => void copyText(rpcCommand, "lệnh khởi chạy")}
                      className="shrink-0 rounded-md border border-white/15 bg-white/5 px-3 py-2 text-xs font-medium text-white hover:bg-white/10"
                    >
                      Sao chép
                    </button>
                  </div>
                </div>
              </details>
            </div>
          )}
        </div>
        )}
      </div>

      <form onSubmit={profile.handleSubmit(saveProfile)} className="mt-10 max-w-xl">
        <label className="text-white text-sm" htmlFor="display_name">
          Tên hiển thị
        </label>
        <input
          id="display_name"
          type="text"
          autoComplete="name"
          {...profile.register("display_name", {
            required: "Tên hiển thị không được để trống",
            maxLength: { value: 40, message: "Tên hiển thị không quá 40 ký tự" },
          })}
          className="mt-2 text-white w-full border border-gray-700 rounded-md px-4 py-3 text-sm focus:outline-none focus:border-white bg-[#1E2545]"
        />
        {profile.formState.errors.display_name && (
          <p className="text-red-500 text-xs mt-1">
            {profile.formState.errors.display_name.message}
          </p>
        )}
        <button
          type="submit"
          disabled={profileBusy}
          className="bg-primary text-black px-5 py-3 rounded-lg text-sm font-semibold mt-4 disabled:opacity-60"
        >
          {profileBusy ? "Đang lưu..." : "Lưu thay đổi"}
        </button>
      </form>

      <form onSubmit={password.handleSubmit(savePassword)} className="mt-12 max-w-xl">
        <h2 className="text-white text-lg font-medium">
          {user.has_password ? "Đổi mật khẩu" : "Đặt mật khẩu"}
        </h2>
        {!user.has_password && (
          <p className="mt-1.5 text-xs text-gray-400">
            Tài khoản của bạn được tạo qua Discord. Đặt mật khẩu để có thể đăng nhập bằng tên đăng
            nhập hoặc hủy liên kết Discord khi cần.
          </p>
        )}
        {user.has_password && (
          <PasswordField
            id="current_password"
            label="Mật khẩu hiện tại"
            autoComplete="current-password"
            register={password.register("current_password", {
              required: "Nhập mật khẩu hiện tại",
            })}
            error={password.formState.errors.current_password?.message}
          />
        )}
        <PasswordField
          id="new_password"
          label="Mật khẩu mới"
          autoComplete="new-password"
          register={password.register("new_password", {
            required: "Nhập mật khẩu mới",
            minLength: { value: 8, message: "Mật khẩu có ít nhất 8 ký tự" },
            maxLength: { value: 128, message: "Mật khẩu không quá 128 ký tự" },
          })}
          error={password.formState.errors.new_password?.message}
        />
        <PasswordField
          id="confirmation"
          label="Nhập lại mật khẩu mới"
          autoComplete="new-password"
          register={password.register("confirmation", {
            required: "Nhập lại mật khẩu mới",
            validate: (value) =>
              value === password.watch("new_password") || "Mật khẩu xác nhận không khớp",
          })}
          error={password.formState.errors.confirmation?.message}
        />
        <button
          type="submit"
          disabled={passwordBusy}
          className="bg-primary text-black px-5 py-3 rounded-lg text-sm font-semibold mt-4 disabled:opacity-60"
        >
          {passwordBusy ? "Đang lưu..." : user.has_password ? "Đổi mật khẩu" : "Đặt mật khẩu"}
        </button>
      </form>
      <button
        type="button"
        onClick={() => void logout()}
        className="text-white hover:text-primary text-sm mt-12"
      >
        Đăng xuất
      </button>
    </AccountShell>
  );
}

function PasswordField({
  id,
  label,
  autoComplete,
  register,
  error,
}: {
  id: string;
  label: string;
  autoComplete: string;
  register: UseFormRegisterReturn;
  error?: string;
}): ReactElement {
  return (
    <label htmlFor={id} className="block mt-4 text-white text-sm">
      {label}
      <input
        id={id}
        type="password"
        autoComplete={autoComplete}
        {...register}
        className="mt-2 text-white w-full border border-gray-700 rounded-md px-4 py-3 text-sm focus:outline-none focus:border-white bg-[#1E2545]"
      />
      {error && <span className="block text-red-500 text-xs mt-1">{error}</span>}
    </label>
  );
}

function AccountShell({ children }: { children: ReactNode }): ReactElement {
  return <section className="max-w-6xl mx-auto px-5 py-16 min-h-[60vh]">{children}</section>;
}
