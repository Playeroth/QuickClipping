import React from "react";
import { TriangleAlert, X } from "lucide-react";
import { cx, ui } from "../../styles/ui";

interface SectionCardProps {
  title?: string;
  headerRight?: React.ReactNode;
  variant?: "section" | "sidebar";
  className?: string;
  children: React.ReactNode;
}

export const SectionCard: React.FC<SectionCardProps> = ({
  title,
  headerRight,
  variant = "section",
  className,
  children,
}) => (
  <section className={cx(ui.card[variant], className)}>
    {title && (
      <div className="flex items-center justify-between">
        <h3 className={ui.heading.section}>{title}</h3>
        {headerRight}
      </div>
    )}
    {children}
  </section>
);

export const NoticeBanner: React.FC<{ message: string; onDismiss: () => void }> = ({
  message,
  onDismiss,
}) => (
  <div role="alert" className={ui.banner.error}>
    <TriangleAlert className="h-3.5 w-3.5 shrink-0" />
    <span className="min-w-0 flex-1">{message}</span>
    <button onClick={onDismiss} className={ui.button.iconGhost} aria-label="Dismiss">
      <X className="h-3.5 w-3.5" />
    </button>
  </div>
);

interface KbdProps {
  children: React.ReactNode;
  className?: string;
}

export const Kbd: React.FC<KbdProps> = ({ children, className }) => (
  <kbd className={cx(ui.kbd, className)}>{children}</kbd>
);
