import React from "react";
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

interface KbdProps {
  children: React.ReactNode;
  className?: string;
}

export const Kbd: React.FC<KbdProps> = ({ children, className }) => (
  <kbd className={cx(ui.kbd, className)}>{children}</kbd>
);
