<script lang="ts">
  import { invoke, SeelenCommand, Widget } from "@seelen-ui/lib";
  import type {
    AppNotification,
    ToastActionActivationType,
    ToastActionsChild,
    ToastBindingChild,
    ToastImage,
  } from "@seelen-ui/lib/types";
  import Icon from "libs/ui/svelte/components/Icon/Icon.svelte";
  import FileIcon from "libs/ui/svelte/components/Icon/FileIcon.svelte";
  import moment from "moment";

  interface Props {
    notification: AppNotification;
    onClose?: () => void;
  }

  let { notification, onClose }: Props = $props();

  let inputData = $state<Record<string, string>>({});
  let activating = $state(false);

  const hasUnsentInput = $derived(
    Object.values(inputData).some((value) => value.trim().length > 0),
  );

  // Preserve unsent inline quick-reply drafts across focus loss; Svelte tears down the
  // inhibitor automatically when the draft clears or the notification unmounts.
  $effect(() => {
    if (!hasUnsentInput) return;
    return Widget.getCurrent().inhibitIdleClose();
  });

  const toastContent = $derived(splitToastContent(notification));
  const logoImage = $derived(toastContent.logoImage);
  const heroImage = $derived(toastContent.heroImage);
  const body = $derived(toastContent.body);
  const actions = $derived(toastContent.actions);

  function handleInputChange(key: string, value: string) {
    if (activating) return;
    inputData = { ...inputData, [key]: value };
  }

  async function handleAction(args: string, method: ToastActionActivationType) {
    if (activating) return;
    activating = true;
    const release = await Widget.getCurrent().acquireIdleCloseLease();
    if (!release) {
      activating = false;
      return;
    }
    const submittedInput = { ...inputData };
    try {
      await invoke(SeelenCommand.ActivateNotification, {
        id: notification.id,
        umid: notification.appUmid,
        args,
        activationType: method,
        inputData: submittedInput,
      });
      // Only clear fields whose values still match what was submitted so any newer edits are preserved.
      const remaining: Record<string, string> = {};
      for (const [key, value] of Object.entries(inputData)) {
        if (submittedInput[key] !== value) {
          remaining[key] = value;
        }
      }
      inputData = remaining;
    } catch (error) {
      console.error("Failed to handle notification action:", error);
    } finally {
      activating = false;
      release();
    }
  }

  async function handleClose(e: MouseEvent) {
    e.stopPropagation();
    try {
      await invoke(SeelenCommand.NotificationsClose, { id: notification.id });
      onClose?.();
    } catch (error) {
      console.error("Failed to close notification:", error);
    }
  }

  function handleNotificationClick() {
    handleAction(notification.content["@launch"] ?? "", notification.content["@activationType"]);
  }

  function splitToastContent(notification: AppNotification) {
    const toast = notification.content;
    const template = toast.visual.binding["@template"];
    const actions = toast.actions?.$value || [];

    let logoImage: ToastImage | null = null;
    let heroImage: ToastImage | null = null;
    const body: ToastBindingChild[] = [];

    for (const entry of toast.visual.binding.$value) {
      if ("image" in entry) {
        if (
          entry.image["@placement"] === "AppLogoOverride" ||
          (!entry.image["@placement"] && !logoImage && template.startsWith("ToastImageAndText"))
        ) {
          logoImage = entry.image;
          continue;
        }

        if (entry.image["@placement"] === "Hero") {
          heroImage = entry.image;
          continue;
        }
      }
      body.push(entry);
    }

    return { logoImage, heroImage, body, actions };
  }
</script>

<div
  class="notification"
  role="button"
  tabindex="0"
  onclick={handleNotificationClick}
  onkeydown={(e) => {
    if (e.target !== e.currentTarget) return;
    if (e.key === "Enter" || e.key === " ") {
      handleNotificationClick();
    }
  }}
>
  <div class="notification-header">
    <div class="notification-header-info">
      <FileIcon class="notification-icon" umid={notification.appUmid} />
      <div>{notification.appName}</div>
      <span>-</span>
      <div>
        {moment(notification.date).fromNow()}
      </div>
    </div>
    <button data-skin="transparent" onclick={handleClose}>
      <Icon iconName="IoClose" />
    </button>
  </div>

  <div class="notification-body">
    {#if logoImage && logoImage["@src"]}
      <img
        src={logoImage["@src"]}
        alt={logoImage["@alt"] || ""}
        class="notification-body-logo-image"
        class:notification-body-logo-image-circle={logoImage["@hint-crop"] === "Circle"}
      />
    {/if}

    <div class="notification-body-content">
      {#each body as entry, index (index)}
        {#if "text" in entry}
          <p>{entry.text.$value}</p>
        {:else if "image" in entry && entry.image["@src"]}
          {#if entry.image["@placement"] !== "AppLogoOverride" && entry.image["@placement"] !== "Hero"}
            <img src={entry.image["@src"]} alt={entry.image["@alt"] || ""} />
          {/if}
        {:else if "group" in entry}
          <div class="notification-group">
            {#each entry.group.subgroup as subgroup, subIndex (subIndex)}
              <div class="notification-subgroup">
                {#each subgroup.$value as subEntry, subEntryIndex (subEntryIndex)}
                  {#if "text" in subEntry}
                    <p>{subEntry.text.$value}</p>
                  {:else if "image" in subEntry && subEntry.image["@src"]}
                    <img src={subEntry.image["@src"]} alt={subEntry.image["@alt"] || ""} />
                  {/if}
                {/each}
              </div>
            {/each}
          </div>
        {/if}
      {/each}
    </div>

    {#if heroImage && heroImage["@src"]}
      <img
        src={heroImage["@src"]}
        alt={heroImage["@alt"] || ""}
        class="notification-body-hero-image"
      />
    {/if}
  </div>

  {#if actions.length > 0}
    <div class="notification-actions">
      {#each actions as entry, index (index)}
        {#if "input" in entry}
          {@const input = entry.input}
          {#if input["@type"] === "Text"}
            <input
              type="text"
              data-skin="default"
              disabled={activating}
              placeholder={input["@placeHolderContent"] || ""}
              value={inputData[input["@id"]] || ""}
              onclick={(e) => e.stopPropagation()}
              onkeydown={(e) => e.stopPropagation()}
              oninput={(e) => handleInputChange(input["@id"], e.currentTarget.value)}
            />
          {:else if input["@type"] === "Selection"}
            <select
              data-skin="default"
              disabled={activating}
              value={inputData[input["@id"]]}
              onclick={(e) => e.stopPropagation()}
              onkeydown={(e) => e.stopPropagation()}
              onchange={(e) => handleInputChange(input["@id"], e.currentTarget.value)}
              placeholder={input["@placeHolderContent"]}
            >
              {#each input.selection as opt}
                <option value={opt["@id"]}>{opt["@content"]}</option>
              {/each}
            </select>
          {/if}
        {:else if "action" in entry}
          {@const action = entry.action}
          {#if action["@placement"] !== "ContextMenu"}
            <button
              data-skin="default"
              disabled={activating}
              title={action["@hint-toolTip"] || ""}
              onclick={(e) => {
                e.stopPropagation();
                handleAction(action["@arguments"], action["@activationType"]);
              }}
              onkeydown={(e) => e.stopPropagation()}
            >
              {action["@content"]}
            </button>
          {/if}
        {/if}
      {/each}
    </div>
  {/if}
</div>
