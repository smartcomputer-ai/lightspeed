import type { ReactNode } from "react";
import { CodeBlock, InlineCode } from "@/components/ui/code-block";
import { Table, TableBody, TableCard, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { RejectIcon, SelectedIcon } from "@/icons";
import { cn } from "@/lib/utils";

/// One prop of a component, as its reference table lists it.
export type PropDoc = {
  name: string;
  type: string;
  /** Left out for a prop without a default. */
  default?: string;
  /** May be left out, without a default. */
  optional?: boolean;
  description: ReactNode;
};

/// The written documentation of a component, under its examples in the UI
/// overview: how to use it, when to and when not to, what the keyboard and
/// screen readers get, and its props.
export function ComponentDocs({ code, file, use, avoid, accessibility, props }: {
  /** The shortest complete use of it. */
  code: string;
  /** What the code's header says. */
  file: string;
  use: ReactNode[];
  avoid: ReactNode[];
  accessibility: ReactNode[];
  props: PropDoc[];
}) {
  return (
    <div className="grid w-full min-w-0 gap-8 text-sm leading-relaxed">
      <DocPart title="Use">
        <CodeBlock language={file} code={code} />
      </DocPart>
      <div className="grid gap-8 md:grid-cols-2">
        <DocPart title="Do">
          <Points items={use} icon={<SelectedIcon className="text-success" />} />
        </DocPart>
        <DocPart title="Don't">
          <Points items={avoid} icon={<RejectIcon className="text-danger" />} />
        </DocPart>
      </div>
      <DocPart title="Keyboard and screen readers">
        <Points items={accessibility} />
      </DocPart>
      <DocPart title="Props">
        <TableCard>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Prop</TableHead>
                <TableHead>Type</TableHead>
                <TableHead>Default</TableHead>
                <TableHead>What it does</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {props.map((prop) => (
                <TableRow key={prop.name} className="[&>td]:align-top">
                  <TableCell><InlineCode>{prop.name}</InlineCode></TableCell>
                  <TableCell className="max-w-56 font-mono text-xs whitespace-normal text-muted-foreground">{prop.type}</TableCell>
                  <TableCell className="text-xs text-muted-foreground">
                    {prop.default ? <span className="font-mono">{prop.default}</span> : prop.optional ? "none" : "required"}
                  </TableCell>
                  <TableCell className="min-w-64 whitespace-normal">{prop.description}</TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </TableCard>
      </DocPart>
    </div>
  );
}

function DocPart({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="grid min-w-0 content-start gap-3">
      <h4 className="text-base font-semibold">{title}</h4>
      {children}
    </section>
  );
}

/// A list of short points, each with the icon of its kind, or a bullet.
function Points({ items, icon }: { items: ReactNode[]; icon?: ReactNode }) {
  return (
    <ul className={cn("grid max-w-3xl gap-2 text-foreground/85", !icon && "list-disc pl-5")}>
      {items.map((item, index) => (
        <li key={index} className={cn(icon && "grid grid-cols-[auto_minmax(0,1fr)] gap-x-2")}>
          {icon && <span className="flex h-lh items-center [&_svg]:size-4" aria-hidden>{icon}</span>}
          <span>{item}</span>
        </li>
      ))}
    </ul>
  );
}
