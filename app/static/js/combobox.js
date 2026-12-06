// Shared IME-safe ARIA combobox keyboard & active-option controller.

import { $, escHtml, prepareSearchQuery, preparedSearchMatches } from './utils.js';
import { t } from './i18n.js';

export function isImeComposingKey(e) {
  return Boolean(e && (e.isComposing || e.keyCode === 229));
}

export function createComboboxController({
  getInput,
  getListbox,
  getOptions,
  isOpen,
  open,
  close,
  onSelect,
  activeClass = 'active',
  syncAriaSelected = true,
  idPrefix = '',
}) {
  let activeIndex = -1;
  let prevActiveEl = null;
  const initializedOptions = new WeakSet();

  function optionsList() {
    if (typeof getOptions === 'function') {
      return getOptions() || [];
    }
    const listbox = typeof getListbox === 'function' ? getListbox() : null;
    return listbox ? Array.from(listbox.querySelectorAll('[role="option"]')) : [];
  }

  function setOptionActiveState(option, isCurrent, index) {
    if (!option) return;
    if (idPrefix && !option.id && index >= 0) {
      option.id = `${idPrefix}${index}`;
    }
    option.classList.toggle(activeClass, isCurrent);
    if (syncAriaSelected && typeof option.setAttribute === 'function') {
      option.setAttribute('aria-selected', isCurrent ? 'true' : 'false');
    }
  }

  function syncActive(providedOptions = null) {
    const options = providedOptions || optionsList();
    const active = activeIndex >= 0 && activeIndex < options.length ? options[activeIndex] : null;
    const needsFullInit = options.length > 0 && !initializedOptions.has(options[0]);
    if (needsFullInit) {
      for (let index = 0; index < options.length; index += 1) {
        const option = options[index];
        initializedOptions.add(option);
        setOptionActiveState(option, index === activeIndex, index);
      }
    } else {
      if (prevActiveEl && prevActiveEl !== active) {
        setOptionActiveState(prevActiveEl, false, -1);
      }
      if (active) {
        initializedOptions.add(active);
        setOptionActiveState(active, true, activeIndex);
      }
    }
    prevActiveEl = active;
    const input = typeof getInput === 'function' ? getInput() : null;
    if (!input) return;
    if (active && active.id) {
      input.setAttribute?.('aria-activedescendant', active.id);
    } else if (typeof input.removeAttribute === 'function') {
      input.removeAttribute('aria-activedescendant');
    }
  }

  function reset() {
    activeIndex = -1;
    prevActiveEl = null;
    syncActive();
  }

  function move(step) {
    if (typeof isOpen === 'function' && !isOpen() && typeof open === 'function') {
      open();
    }
    const options = optionsList();
    if (!options.length) return -1;
    const count = options.length;
    activeIndex = activeIndex < 0
      ? (step > 0 ? 0 : count - 1)
      : (activeIndex + step + count) % count;
    options[activeIndex]?.scrollIntoView?.({block: 'nearest'});
    syncActive(options);
    return activeIndex;
  }

  function moveToEdge(toEnd) {
    if (typeof isOpen === 'function' && !isOpen() && typeof open === 'function') {
      open();
    }
    const options = optionsList();
    if (!options.length) return -1;
    activeIndex = toEnd ? options.length - 1 : 0;
    options[activeIndex]?.scrollIntoView?.({block: 'nearest'});
    syncActive(options);
    return activeIndex;
  }

  function selectActive() {
    const options = optionsList();
    if (!options.length) return false;
    const option = options[activeIndex >= 0 ? activeIndex : 0];
    if (!option) return false;
    if (typeof onSelect === 'function') {
      return onSelect(option) !== false;
    }
    return false;
  }

  function handleKeyDown(e, { selectOnlyWhenOpen = false } = {}) {
    if (isImeComposingKey(e)) return false;
    const openNow = typeof isOpen === 'function' ? Boolean(isOpen()) : true;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      move(e.key === 'ArrowDown' ? 1 : -1);
      return true;
    }
    if ((e.key === 'Home' || e.key === 'End') && openNow) {
      e.preventDefault();
      moveToEdge(e.key === 'End');
      return true;
    }
    if (e.key === 'Enter' && (!selectOnlyWhenOpen || openNow)) {
      const handled = selectActive();
      if (handled || !selectOnlyWhenOpen) e.preventDefault();
      return handled;
    }
    if (e.key === 'Escape') {
      e.stopPropagation();
      if (typeof close === 'function') close();
      return true;
    }
    return false;
  }

  function closeMenu() {
    if (typeof close === 'function') close();
  }

  return {
    reset,
    syncActive,
    move,
    moveToEdge,
    selectActive,
    close: closeMenu,
    handleKeyDown,
    getActiveIndex: () => activeIndex,
    setActiveIndex(index) {
      activeIndex = index;
      syncActive();
    },
  };
}

export function handleComboboxKeydown(e, actions, { selectOnlyWhenOpen = false } = {}) {
  if (isImeComposingKey(e)) return false;
  const openNow = typeof actions?.isOpen === 'function' ? Boolean(actions.isOpen()) : true;
  if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault();
    actions?.onMove?.(e.key === 'ArrowDown' ? 1 : -1);
    return true;
  }
  if ((e.key === 'Home' || e.key === 'End') && openNow && typeof actions?.onMoveEdge === 'function') {
    e.preventDefault();
    actions.onMoveEdge(e.key === 'End');
    return true;
  }
  if (e.key === 'Enter' && (!selectOnlyWhenOpen || openNow)) {
    const handled = actions?.onSelect?.();
    if (handled || !selectOnlyWhenOpen) e.preventDefault();
    return Boolean(handled);
  }
  if (e.key === 'Escape') {
    e.stopPropagation();
    actions?.onClose?.();
    return true;
  }
  return false;
}

// Searchable artist combobox paired with a hidden/mirrored `<select>` so large
// artist libraries stay instant and pinyin-searchable while preserving `<select>`
// value/option contracts.
export function createArtistSelectCombobox({
  inputSelector,
  selectSelector,
  listboxSelector,
  comboSelector = '',
  emptyLabel = '',
  getArtists,
  onPick,
  idPrefix = 'artist-select-option-',
  limit = 500,
}) {
  let typing = false;

  const getInput = () => $(inputSelector);
  const getSelect = () => $(selectSelector);
  const getListbox = () => $(listboxSelector);
  const isOpen = () => {
    const listbox = getListbox();
    return Boolean(listbox && !listbox.hidden);
  };

  function rows() {
    const list = typeof getArtists === 'function' ? getArtists() : [];
    return Array.isArray(list) ? list.filter(item => item && item.id != null) : [];
  }

  function displayLabelForValue(val) {
    const clean = String(val || '');
    if (!clean) return '';
    const artist = rows().find(item => String(item.id) === clean);
    return artist ? String(artist.name || artist.path || t('画师 #{id}', {id: artist.id})) : '';
  }

  function syncInputDisplay() {
    const input = getInput();
    const select = getSelect();
    if (!input) return;
    if (select) input.disabled = Boolean(select.disabled);
    input.value = displayLabelForValue(select?.value);
  }

  function render(explicitQuery = null) {
    const input = getInput();
    const select = getSelect();
    const listbox = getListbox();
    if (!input || !listbox) return;
    const all = rows();
    const query = explicitQuery !== null
      ? String(explicitQuery).trim()
      : (typing ? String(input.value || '').trim() : '');
    let matches;
    if (query) {
      const prepared = prepareSearchQuery(query);
      matches = [];
      for (let i = 0; i < all.length; i += 1) {
        const artist = all[i];
        if (preparedSearchMatches(prepared, artist.name, artist.path, artist.id, artist.search_text)) {
          matches.push(artist);
          if (limit && matches.length >= limit) break;
        }
      }
    } else {
      matches = limit && all.length > limit ? all.slice(0, limit) : all;
    }
    const picked = String(select?.value || '');
    if (picked && !query && !matches.some(artist => String(artist.id) === picked)) {
      const current = all.find(artist => String(artist.id) === picked);
      if (current) matches = [current, ...matches];
    }
    const items = [];
    if (emptyLabel) {
      const selectedCls = !picked ? ' active' : '';
      items.push(`<li role="option" data-artist-combo-value="" class="${selectedCls}">${escHtml(t(emptyLabel))}</li>`);
    }
    for (const artist of matches) {
      const idStr = String(artist.id);
      const label = String(artist.name || artist.path || t('画师 #{id}', {id: artist.id}));
      const title = String(artist.path || label);
      const selectedCls = picked === idStr ? ' active' : '';
      items.push(`<li role="option" data-i18n-skip data-i18n-skip-subtree data-artist-combo-value="${escHtml(idStr)}" class="${selectedCls}" title="${escHtml(title)}">${escHtml(label)}</li>`);
    }
    if (!items.length) {
      items.push(`<li class="artist-combo-empty" role="presentation">${escHtml(t('没有匹配的画师'))}</li>`);
    }
    listbox.innerHTML = items.join('');
    controller.reset();
  }

  function open(keepTyping = false) {
    const input = getInput();
    const listbox = getListbox();
    if (!input || !listbox || input.disabled) return;
    typing = Boolean(keepTyping);
    render(typing ? input.value : '');
    listbox.hidden = false;
    input.setAttribute('aria-expanded', 'true');
  }

  function close() {
    const input = getInput();
    const listbox = getListbox();
    typing = false;
    if (!input || !listbox) return;
    controller.reset();
    listbox.hidden = true;
    input.setAttribute('aria-expanded', 'false');
    syncInputDisplay();
  }

  function pick(value) {
    const select = getSelect();
    const valStr = String(value ?? '');
    if (select) select.value = valStr;
    typing = false;
    close();
    if (typeof onPick === 'function') onPick(valStr);
  }

  const controller = createComboboxController({
    getInput,
    getListbox,
    getOptions: () => {
      const listbox = getListbox();
      return listbox ? Array.from(listbox.querySelectorAll('[data-artist-combo-value]')) : [];
    },
    isOpen,
    open: () => open(false),
    close,
    onSelect: option => {
      pick(option.dataset.artistComboValue ?? '');
    },
    idPrefix,
  });

  function sync() {
    const input = getInput();
    const select = getSelect();
    if (!input) return;
    if (select) input.disabled = Boolean(select.disabled);
    if (isOpen()) {
      render(typing ? input.value : '');
    } else if (!typing) {
      syncInputDisplay();
    }
  }

  function bind() {
    const input = getInput();
    const listbox = getListbox();
    if (input && !input.dataset?.artistComboBound) {
      if (input.dataset) input.dataset.artistComboBound = '1';
      input.addEventListener('focus', () => {
        open(false);
        input.select?.();
      });
      input.addEventListener('click', () => {
        if (!isOpen()) open(false);
      });
      let composing = false;
      input.addEventListener('compositionstart', () => {
        composing = true;
      });
      input.addEventListener('compositionend', () => {
        composing = false;
        open(true);
      });
      input.addEventListener('input', e => {
        if (composing || e?.isComposing) return;
        open(true);
      });
      input.addEventListener('keydown', e => {
        controller.handleKeyDown(e, { selectOnlyWhenOpen: true });
      });
    }
    if (listbox && !listbox.dataset?.artistComboBound) {
      if (listbox.dataset) listbox.dataset.artistComboBound = '1';
      listbox.addEventListener('click', e => {
        const target = e.target instanceof Element ? e.target : null;
        const option = target?.closest('[data-artist-combo-value]');
        if (option && listbox.contains(option)) {
          pick(option.dataset.artistComboValue ?? '');
        }
      });
    }
  }

  function closeIfOutside(target) {
    if (!isOpen()) return;
    const rootSel = comboSelector || inputSelector;
    if (target instanceof Element && target.closest(rootSel)) return;
    close();
  }

  return {
    sync,
    open,
    close,
    pick,
    bind,
    closeIfOutside,
    isOpen,
    move: controller.move,
    selectActive: controller.selectActive,
  };
}
