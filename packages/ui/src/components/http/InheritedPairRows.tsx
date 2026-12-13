import { CountBadge } from "../CountBadge";
import { DetailsBanner } from "../DetailsBanner";
import { Dropdown } from "../Dropdown";
import { useEditorHost } from "../EditorHost";
import { Icon } from "../Icon";
import { IconButton } from "../IconButton";
import { PairEditorRow } from "../pairs/PairEditor";
import { HStack } from "../Stacks";
import { Tooltip } from "../Tooltip";
import type { HttpPairView } from "./types";

type InheritedRow = {
  pair: HttpPairView;
  action: "override" | "dynamic" | null;
};

type Props<Row extends InheritedRow> = {
  label?: string;
  rows: Row[];
  sourceLabel: (row: Row) => string;
  maskValue?: (pair: HttpPairView) => boolean;
  onOverride?: (row: Row, enabled: boolean) => void;
};

export function InheritedPairRows<Row extends InheritedRow>({
  label = "Inherited",
  rows,
  sourceLabel,
  maskValue,
  onOverride,
}: Props<Row>) {
  const { useDetailsBannerStoredValue } = useEditorHost();
  if (rows.length === 0) return null;

  return (
    <DetailsBanner
      useStoredValue={useDetailsBannerStoredValue}
      color="secondary"
      className="text-sm max-h-64 overflow-y-auto px-0! [&_summary]:px-3"
      defaultOpen
      summary={
        <HStack>
          {label} <CountBadge count={rows.length} />
        </HStack>
      }
    >
      {rows.map((row, index) => {
        const { pair, action } = row;
        const source = sourceLabel(row);
        // Never give a hidden value to CodeMirror, including its template widgets and history.
        const masked = !!pair.value && maskValue?.(pair) === true;
        const value = masked ? "••••••••" : pair.value;
        const dynamic = action === "dynamic";
        const description = [source, pair.name, masked ? "Value hidden" : value];
        if (dynamic) description.push("Resolved at send time");
        const title = description.join("\n");
        const actionLabel = `Actions for ${pair.name} · ${source}`;
        const id = pair.id ?? `inherited-${index}`;
        return (
          <div key={`${id}.${index}.${masked}`} role="group" aria-label={title} title={title}>
            <PairEditorRow
              index={index}
              disabled
              readOnly
              className="py-1 [&>label]:translate-x-2 [&_.opacity-disabled]:opacity-80"
              pair={{ id, name: pair.name, value, enabled: true }}
              stateKey={null}
              nameAutocompleteFunctions
              nameAutocompleteVariables
              valueAutocompleteFunctions
              valueAutocompleteVariables
              readOnlyActions={
                action === "override" && onOverride ? (
                  <Dropdown
                    items={[
                      {
                        type: "separator",
                        label: (
                          <span className="block truncate max-w-48" title={source}>
                            {source}
                          </span>
                        ),
                      },
                      { label: "Override", onSelect: () => onOverride(row, true) },
                      { label: "Disable", onSelect: () => onOverride(row, false) },
                    ]}
                  >
                    <IconButton
                      icon="ellipsis_vertical"
                      iconSize="sm"
                      size="xs"
                      title={actionLabel}
                      aria-label={actionLabel}
                      className="text-text-subtlest"
                    />
                  </Dropdown>
                ) : (
                  <Tooltip
                    tabIndex={0}
                    content={title}
                    className="w-xs justify-center text-text-subtlest"
                  >
                    <Icon size="sm" icon={dynamic ? "clock" : "info"} />
                    <span className="sr-only">{dynamic ? "Resolved at send time" : source}</span>
                  </Tooltip>
                )
              }
            />
          </div>
        );
      })}
    </DetailsBanner>
  );
}
