<script lang="ts">
  /**
   * Marks a reverse (`ssh -R`) tunnel next to its route or port. Words, not
   * colour or an icon alone; square-cornered so it never reads as a user tag.
   * Decorative to AT: every caller also exposes `describeReverseRoute()`.
   */
</script>

<span class="reverse" aria-hidden="true">Reverse</span>

<style>
  .reverse {
    flex: none;
    padding: 0 var(--sp-2);
    border: var(--border-w) solid var(--border-strong);
    border-radius: var(--radius-xs);
    color: var(--text-2);
    font-family: var(--font-ui);
    font-size: var(--fs-label);
    line-height: var(--lh-label);
    font-weight: var(--fw-label);
    white-space: nowrap;
  }
</style>
