import { useEffect, useRef, useState } from "react";
import type { ReactElement } from "react";
import Link from "next/link";
import clsx from "clsx";
import { useAuth } from "@/context/AuthContext";
import { formatWatchClock, getMyPresence } from "@/lib/account";
import type { WatchingPresence } from "@/lib/account";
import { paths } from "@/lib/paths";
import { isDiscordActivity, useDiscordActivityStatus } from "@/lib/discordActivity";

export default function AccountButton(): ReactElement | null {
  const { user, loading, openAuth, logout } = useAuth();
  const [open, setOpen] = useState(false);
  const [avatarError, setAvatarError] = useState(false);
  const [presence, setPresence] = useState<WatchingPresence | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const activityStatus = useDiscordActivityStatus();

  useEffect(() => {
    const onMouseDown = (event: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(event.target as Node)) setOpen(false);
    };
    document.addEventListener("mousedown", onMouseDown);
    return () => document.removeEventListener("mousedown", onMouseDown);
  }, []);

  useEffect(() => {
    setAvatarError(false);
  }, [user?.discord?.avatar]);

  useEffect(() => {
    if (!user) {
      setPresence(null);
      return undefined;
    }
    if (!open) return undefined;
    let active = true;
    void getMyPresence()
      .then((result) => {
        if (active) setPresence(result.presence);
      })
      .catch(() => undefined);
    return () => {
      active = false;
    };
  }, [open, user]);

  if (loading) return null;
  if (!user && isDiscordActivity()) {
    // Inside Discord the account is the Discord one; there is no password sign-in to offer.
    const pending = activityStatus === "pending";
    const failed = activityStatus === "failed";
    return (
      <div className="flex items-center gap-2 text-[13px] text-white">
        {failed ? <span className="text-white/70">Chưa đăng nhập được Discord.</span> : null}
        <button
          type="button"
          disabled={pending}
          className="inline-flex items-center gap-2 whitespace-nowrap rounded-full border border-white/25 px-3 py-1.5 transition-colors hover:border-primary hover:text-primary disabled:opacity-60"
          onClick={() => openAuth("login")}
        >
          <i className="fa-brands fa-discord text-xs" aria-hidden="true" />
          {pending ? "Đang đăng nhập…" : failed ? "Thử lại" : "Đăng nhập Discord"}
        </button>
      </div>
    );
  }
  if (!user) {
    return (
      <button
        type="button"
        className="inline-flex items-center gap-2 whitespace-nowrap rounded-full border border-white/25 px-3 py-1.5 text-[13px] text-white transition-colors hover:border-primary hover:text-primary"
        onClick={() => openAuth("login")}
      >
        <i className="fa-solid fa-user text-xs" aria-hidden="true" />
        Đăng nhập
      </button>
    );
  }

  const initial = user.display_name.trim().charAt(0).toUpperCase() || "A";
  const discordAvatar = user.discord?.avatar && !avatarError ? user.discord.avatar : null;
  const handleLogout = async () => {
    setOpen(false);
    await logout();
  };

  return (
    <div className="relative z-50" ref={rootRef}>
      <button
        type="button"
        aria-expanded={open}
        aria-label="Mở menu tài khoản"
        onClick={() => setOpen((value) => !value)}
        className="flex items-center space-x-2 focus:outline-none"
      >
        {discordAvatar ? (
          <span className="inline-flex h-10 w-10 overflow-hidden rounded-full border-2 border-white bg-[#1E2545] hover:opacity-80">
            <img
              src={discordAvatar}
              alt={user.display_name}
              className="h-full w-full object-cover"
              onError={() => setAvatarError(true)}
            />
          </span>
        ) : (
          <span className="border-2 border-white hover:opacity-80 h-10 w-10 rounded-full bg-primary text-black inline-flex items-center justify-center font-semibold">
            {initial}
          </span>
        )}
        <i
          className={clsx(
            "fa-solid fa-caret-down text-white transition-transform duration-200",
            open && "rotate-180",
          )}
        />
      </button>
      {open && (
        <div className="absolute right-0 top-[3rem] w-[15.5rem] overflow-hidden rounded-lg bg-body shadow-xl animate-fade-in-up origin-top-right">
          <div className="p-4 border-b border-white/10">
            <span className="block truncate text-white text-xs font-medium">
              {user.display_name}
            </span>
            <p className="text-gray-300 text-xs mt-1 truncate">@{user.username}</p>
            {presence && (
              <Link
                href={paths.watch(presence.film_id, presence.episode_slug)}
                onClick={() => setOpen(false)}
                className="mt-3 block rounded-md border border-white/10 bg-[#1E2545]/80 p-2.5 transition-colors hover:border-[#5865F2]/60 hover:bg-[#1E2545]"
              >
                <div className="flex items-center gap-1.5 text-[10px] font-semibold uppercase tracking-wide text-gray-300">
                  <span
                    className={clsx(
                      "inline-block h-2 w-2 shrink-0 rounded-full",
                      presence.playing ? "bg-emerald-400 animate-pulse" : "bg-amber-400",
                    )}
                  />
                  <span>{presence.playing ? "Đang xem" : "Tạm dừng"}</span>
                </div>
                <p className="mt-1 truncate text-xs font-medium text-white">
                  {presence.film_title}
                </p>
                <div className="mt-0.5 flex items-center justify-between gap-2 text-[11px] text-gray-400">
                  <span className="truncate">{presence.episode_name}</span>
                  <span className="shrink-0 tabular-nums text-gray-300">
                    {presence.duration > 0
                      ? `${formatWatchClock(presence.position)} / ${formatWatchClock(presence.duration)}`
                      : formatWatchClock(presence.position)}
                  </span>
                </div>
              </Link>
            )}
          </div>
          <ul className="flex flex-col py-2">
            <li>
              <Link
                href={paths.continueWatching}
                onClick={() => setOpen(false)}
                className="flex items-center px-4 py-3 text-white hover:bg-white/5 transition-colors space-x-4"
              >
                <i className="fa-solid fa-clock-rotate-left text-xs" />
                <span className="text-xs font-medium">Xem tiếp</span>
              </Link>
            </li>
            <li>
              <Link
                href={paths.saved}
                onClick={() => setOpen(false)}
                className="flex items-center px-4 py-3 text-white hover:bg-white/5 transition-colors space-x-4"
              >
                <i className="fa-solid fa-heart text-xs" />
                <span className="text-xs font-medium">Phim đã lưu</span>
              </Link>
            </li>
            <li>
              <Link
                href={paths.account}
                onClick={() => setOpen(false)}
                className="flex items-center px-4 py-3 text-white hover:bg-white/5 transition-colors space-x-4"
              >
                <i className="fa-solid fa-user text-xs" />
                <span className="text-xs font-medium">Tài khoản</span>
              </Link>
            </li>
          </ul>
          <div className="border-t border-white/10 p-2">
            <button
              type="button"
              onClick={() => void handleLogout()}
              className="w-full flex items-center px-4 py-2 text-white hover:bg-white/5 rounded-lg transition-colors space-x-4"
            >
              <i className="fa-solid fa-right-from-bracket text-xs" />
              <span className="text-xs font-medium">Đăng xuất</span>
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
