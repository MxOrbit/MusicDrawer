import { Badge, Button, Input, NativeSelect, TextInput } from '@mantine/core';
import { IconUpload } from '@tabler/icons-react';
import { useId, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { components } from '../../../api/schema';
import type { EditorFile } from './types';
import { lyricVersionMessages, type LyricVersionMessage } from './lyricVersionMessages';
import classes from './LyricVersions.module.css';

type LyricVersion = components['schemas']['LyricVersion'];
type LyricEdit = components['schemas']['LyricEdit'];

interface LyricVersionsProps {
  file: EditorFile;
  edits: LyricEdit[];
  onChange: (edits: LyricEdit[]) => void;
  disabled: boolean;
}

type ImportTarget =
  | { mode: 'add' }
  | { mode: 'replace'; version: LyricVersion; editIndex?: number }
  | { mode: 'copy'; version: LyricVersion };

const kinds = ['lyrics', 'translation', 'romanization', 'subtitles'] as const;
const maxBytes = 256 * 1024;
const timedLine = /^\s*\[\d+:[0-5]\d(?:(?:\.|:)\d{1,3})?\]|<\d+:[0-5]\d[.:]\d{1,3}>/m;

// ISO 639-2 terminologic and bibliographic codes from the iso-codes registry.
// qaa–qtz is the range reserved for local use.
const languageCodes = new Set(`
aar abk ace ach ada ady afa afh afr ain aka akk alb ale alg alt amh ang anp apa ara arc arg arm arn
arp art arw asm ast ath aus ava ave awa aym aze bad bai bak bal bam ban baq bas bat bej bel bem ben
ber bho bih bik bin bis bla bnt bod bos bra bre btk bua bug bul bur byn cad cai car cat cau ceb cel
ces cha chb che chg chi chk chm chn cho chp chr chu chv chy cmc cnr cop cor cos cpe cpf cpp cre crh
crp csb cus cym cze dak dan dar day del den deu dgr din div doi dra dsb dua dum dut dyu dzo efi egy
eka ell elx eng enm epo est eus ewe ewo fan fao fas fat fij fil fin fiu fon fra fre frm fro frr frs
fry ful fur gaa gay gba gem geo ger gez gil gla gle glg glv gmh goh gon gor got grb grc gre grn gsw
guj gwi hai hat hau haw heb her hil him hin hit hmn hmo hrv hsb hun hup hye iba ibo ice ido iii ijo
iku ile ilo ina inc ind ine inh ipk ira iro isl ita jav jbo jpn jpr jrb kaa kab kac kal kam kan kar
kas kat kau kaw kaz kbd kha khi khm kho kik kin kir kmb kok kom kon kor kos kpe krc krl kro kru kua
kum kur kut lad lah lam lao lat lav lez lim lin lit lol loz ltz lua lub lug lui lun luo lus mac mad
mag mah mai mak mal man mao map mar mas may mdf mdr men mga mic min mis mkd mkh mlg mlt mnc mni mno
moh mon mos mri msa mul mun mus mwl mwr mya myn myv nah nai nap nau nav nbl nde ndo nds nep new nia
nic niu nld nno nob nog non nor nqo nso nub nwc nya nym nyn nyo nzi oci oji ori orm osa oss ota oto
paa pag pal pam pan pap pau peo per phi phn pli pol pon por pra pro pus que raj rap rar roa roh rom
ron rum run rup rus sad sag sah sai sal sam san sas sat scn sco sel sem sga sgn shn sid sin sio sit
sla slk slo slv sma sme smi smj smn smo sms sna snd snk sog som son sot spa sqi srd srn srp srr ssa
ssw suk sun sus sux swa swe syc syr tah tai tam tat tel tem ter tet tgk tgl tha tib tig tir tiv tkl
tlh tli tmh tog ton tpi tsi tsn tso tuk tum tup tur tut tvl twi tyv udm uga uig ukr umb und urd uzb
vai ven vie vol vot wak wal war was wel wen wln wol xal xho yao yap yid yor ypk zap zbl zen zgh zha
zho znd zul zun zxx zza`.trim().split(/\s+/));

const legacyLanguageCodes = new Map(`
aa:aar ab:abk af:afr ak:aka am:amh ar:ara an:arg as:asm av:ava ae:ave ay:aym az:aze ba:bak bm:bam
be:bel bn:ben bi:bis bo:bod bs:bos br:bre bg:bul ca:cat cs:ces ch:cha ce:che cu:chu cv:chv kw:cor
co:cos cr:cre cy:cym da:dan de:deu dv:div dz:dzo el:ell en:eng eo:epo et:est eu:eus ee:ewe fo:fao
fa:fas fj:fij fi:fin fr:fra fy:fry ff:ful gd:gla ga:gle gl:glg gv:glv gn:grn gu:guj ht:hat ha:hau
he:heb hz:her hi:hin ho:hmo hr:hrv hu:hun hy:hye ig:ibo io:ido ii:iii iu:iku ie:ile ia:ina id:ind
ik:ipk is:isl it:ita jv:jav ja:jpn kl:kal kn:kan ks:kas ka:kat kr:kau kk:kaz km:khm ki:kik rw:kin
ky:kir kv:kom kg:kon ko:kor kj:kua ku:kur lo:lao la:lat lv:lav li:lim ln:lin lt:lit lb:ltz lu:lub
lg:lug mh:mah ml:mal mr:mar mk:mkd mg:mlg mt:mlt mn:mon mi:mri ms:msa my:mya na:nau nv:nav nr:nbl
nd:nde ng:ndo ne:nep nl:nld nn:nno nb:nob no:nor ny:nya oc:oci oj:oji or:ori om:orm os:oss pa:pan
pi:pli pl:pol pt:por ps:pus qu:que rm:roh ro:ron rn:run ru:rus sg:sag sa:san si:sin sk:slk sl:slv
se:sme sm:smo sn:sna sd:snd so:som st:sot es:spa sq:sqi sc:srd sr:srp ss:ssw su:sun sw:swa sv:swe
ty:tah ta:tam tt:tat te:tel tg:tgk tl:tgl th:tha ti:tir to:ton tn:tsn ts:tso tk:tuk tr:tur tw:twi
ug:uig uk:ukr ur:urd uz:uzb ve:ven vi:vie vo:vol wa:wln wo:wol xh:xho yi:yid yo:yor za:zha zh:zho
zu:zul tib:bod cze:ces wel:cym ger:deu gre:ell baq:eus per:fas fre:fra arm:hye ice:isl geo:kat
mac:mkd mao:mri may:msa bur:mya dut:nld rum:ron slo:slk alb:sqi chi:zho`.trim().split(/\s+/).map((pair) => pair.split(':') as [string, string]));

function normalizeLanguage(language?: string | null): string {
  const code = language?.toLowerCase() ?? '';
  return legacyLanguageCodes.get(code) ?? code;
}

function validLanguage(language: string): boolean {
  return language === '' || languageCodes.has(language) || /^q(?:[a-s][a-z]|t[a-z])$/.test(language);
}

function subtitleTime(raw: string): string | null {
  const match = /^(?:(\d+):)?(\d{2}):([0-5]\d)[.,](\d{1,3})$/.exec(raw);
  if (match === null) return null;
  const minutes = Number(match[1] ?? 0) * 60 + Number(match[2]);
  return `[${String(minutes).padStart(2, '0')}:${match[3]}.${match[4]!.padEnd(3, '0')}]`;
}

/** Embedded versions use LRC. Convert subtitle cue starts and strip presentation markup. */
function embeddedText(version: LyricVersion): string | null {
  const { path, text } = version;
  if (!text?.trim() || text.includes('\0')) return null;
  const extension = path?.split('.').pop()?.toLowerCase();
  if (extension !== 'srt' && extension !== 'vtt' && extension !== 'ass') return text;

  const cues: string[] = [];
  if (extension === 'ass') {
    let events = false;
    let fields = ['layer', 'start', 'end', 'style', 'name', 'marginl', 'marginr', 'marginv', 'effect', 'text'];
    for (const raw of text.split(/\r\n?|\n/)) {
      const line = raw.trim();
      if (line.startsWith('[')) events = line.toLowerCase() === '[events]';
      if (!events) continue;
      if (/^format:/i.test(line)) fields = line.slice(7).toLowerCase().split(',').map((field) => field.trim());
      if (!/^dialogue:/i.test(line)) continue;
      const start = fields.indexOf('start');
      const body = fields.indexOf('text');
      if (start < 0 || body !== fields.length - 1) return null;
      const parts = line.slice(9).split(',');
      const time = subtitleTime(parts[start]?.trim() ?? '');
      if (time === null || parts.length <= body) return null;
      const lyric = parts.slice(body).join(',').replace(/\{[^}]*\}/g, '').replace(/\\[nNh]/g, ' ').trim();
      if (lyric) cues.push(time + lyric);
    }
    // ASS permits out-of-order events. Sort by the numeric cue start for LRC.
    cues.sort((a, b) => a.localeCompare(b, 'en', { numeric: true }));
  } else {
    for (const block of text.trim().split(/\r?\n(?:[^\S\r\n]*\r?\n)+/)) {
      const lines = block.split(/\r?\n/);
      if (extension === 'vtt' && /^(?:WEBVTT|NOTE|STYLE|REGION)(?:\s|$)/.test(lines[0] ?? '')) continue;
      const index = lines.findIndex((line) => line.includes('-->'));
      if (index < 0 || index > 1) return null;
      const time = subtitleTime(lines[index]!.split('-->')[0]!.trim());
      if (time === null) return null;
      const lyric = lines.slice(index + 1).join(' ').replace(/<[^>]*>/g, '').trim();
      if (lyric) cues.push(time + lyric);
    }
  }
  return cues.length === 0 ? null : cues.join('\n');
}

function useLyricsTranslation() {
  const { t, i18n } = useTranslation();
  return {
    message: (key: LyricVersionMessage) => t(`lyricVersions.${key}`, { defaultValue: lyricVersionMessages.en.lyricVersions[key] }),
    locale: i18n.resolvedLanguage ?? i18n.language ?? 'en',
  };
}

function LyricsPreview({ text, open }: { text?: string | null; open?: boolean }) {
  const { message } = useLyricsTranslation();
  return (
    <details className={classes.preview} open={open}>
      <summary>{message('preview')}</summary>
      {text == null ? (
        <p className={classes.muted}>{message('previewUnavailable')}</p>
      ) : (
        <pre dir="auto">{text}</pre>
      )}
    </details>
  );
}

export function LyricImport({ target, disabled, onCancel, onSave }: {
  target: ImportTarget;
  disabled: boolean;
  onCancel: () => void;
  onSave: (edit: LyricEdit) => void;
}) {
  const { message, locale } = useLyricsTranslation();
  const title = useId();
  const inputId = useId();
  const languageList = useId();
  const options = useMemo(() => {
    const names = new Intl.DisplayNames([locale], { type: 'language', fallback: 'none' });
    return Array.from(languageCodes, (code) => <option key={code} value={code} label={names.of(code)} />);
  }, [locale]);
  const targetVersion = target.mode === 'add' ? undefined : target.version;
  const [language, setLanguage] = useState(normalizeLanguage(targetVersion?.language));
  const [kind, setKind] = useState(targetVersion?.kind ?? 'lyrics');
  const [text, setText] = useState<string | null>(target.mode === 'copy' ? embeddedText(target.version) : null);
  const [error, setError] = useState<LyricVersionMessage | null>(null);
  const [reading, setReading] = useState(false);
  const request = useRef(0);
  const invalidLanguage = !validLanguage(language);
  const oversizedText = target.mode === 'copy' && text !== null && new TextEncoder().encode(text).length > maxBytes;
  const action = target.mode === 'replace' ? 'replace' : target.mode === 'copy' ? 'copy' : 'add';

  async function readFile(file?: File) {
    const read = ++request.current;
    setText(null);
    setError(null);
    setReading(false);
    if (!file) return;
    if (!/\.(lrc|txt)$/i.test(file.name)) {
      setError('invalidFile');
      return;
    }
    if (file.size > maxBytes) {
      setError('fileTooLarge');
      return;
    }

    setReading(true);
    try {
      const value = new TextDecoder('utf-8', { fatal: true }).decode(await file.arrayBuffer());
      if (read !== request.current) return;
      if (value.trim() === '') setError('emptyFile');
      else if (value.includes('\0')) setError('unreadableFile');
      else setText(value);
    } catch {
      if (read === request.current) setError('unreadableFile');
    } finally {
      if (read === request.current) setReading(false);
    }
  }

  return (
    <section aria-labelledby={title} className={classes.import}>
      <h4 id={title}>{message(action)}</h4>
      {target.mode !== 'copy' && (
        <Input.Wrapper id={inputId} label={message('file')} description={message('fileHint')}>
          <Input id={inputId} type="file" accept=".lrc,.txt" size="xs" disabled={disabled}
            classNames={{ input: classes.fileInput }}
            onChange={(event) => void readFile(event.currentTarget.files?.[0])}
          />
        </Input.Wrapper>
      )}
      <div className={classes.importFields}>
        <TextInput size="xs" label={message('language')} description={message('languageHint')}
          list={languageList} placeholder={message('unspecified')} autoComplete="off" spellCheck={false}
          value={language} onChange={(event) => setLanguage(event.currentTarget.value)}
          error={invalidLanguage ? message('invalidLanguage') : undefined} disabled={disabled}
        />
        <NativeSelect size="xs" label={message('kind')} value={kind} disabled={disabled}
          onChange={(event) => setKind(event.currentTarget.value)}
          data={kinds.map((value) => ({ value, label: message(value) }))}
        />
      </div>
      <datalist id={languageList}>{options}</datalist>
      {reading && <p role="status" className={classes.muted}>{message('reading')}</p>}
      {(error || oversizedText) && <p role="alert" className={classes.error}>{message(error ?? 'fileTooLarge')}</p>}
      {target.mode === 'copy' && text === null && <p role="alert" className={classes.error}>{message('cannotCopy')}</p>}
      {text !== null && <LyricsPreview text={text} open />}
      <div className={classes.actions}>
        <Button type="button" size="compact-sm" variant="default" onClick={onCancel}>{message('cancel')}</Button>
        <Button type="button" size="compact-sm"
          disabled={disabled || reading || text === null || text.trim() === '' || invalidLanguage || oversizedText}
          onClick={() => {
            if (text === null) return;
            onSave({
              ...(target.mode === 'replace' && target.editIndex === undefined ? { id: target.version.id } : {}),
              language: language || null,
              kind,
              text,
            });
          }}
        >{message('stage')}</Button>
      </div>
    </section>
  );
}

interface VersionRow {
  key: string;
  version: LyricVersion;
  edit?: LyricEdit;
  editIndex?: number;
}

export function LyricVersions(props: LyricVersionsProps) {
  return <LyricVersionPanel key={JSON.stringify([props.file.file_id, props.file.revision])} {...props} />;
}

function LyricVersionPanel({ file, edits, onChange, disabled }: LyricVersionsProps) {
  const { message, locale } = useLyricsTranslation();
  const title = useId();
  const [target, setTarget] = useState<ImportTarget | null>(null);
  const displayNames = new Intl.DisplayNames([locale], { type: 'language', fallback: 'none' });
  const draftsById = new Map(edits.flatMap((edit, index) => edit.id == null ? [] : [[edit.id, index] as const]));
  const rows: VersionRow[] = (file.lyric_versions ?? []).map((version) => {
    const editIndex = draftsById.get(version.id);
    return { key: `saved-${version.id}`, version, editIndex, edit: editIndex === undefined ? undefined : edits[editIndex] };
  });
  edits.forEach((edit, editIndex) => {
    if (edit.id != null || edit.text == null) return;
    const key = `draft-${editIndex}`;
    rows.push({
      key, edit, editIndex,
      version: { id: key, language: edit.language, kind: edit.kind, text: edit.text, timed: timedLine.test(edit.text), editable: true },
    });
  });

  const groups = new Map<string, VersionRow[]>();
  for (const row of rows) {
    const language = normalizeLanguage(row.edit?.text != null ? row.edit.language : row.version.language);
    const group = groups.get(language);
    if (group) group.push(row);
    else groups.set(language, [row]);
  }

  function update(editIndex: number | undefined, edit?: LyricEdit) {
    if (disabled) return;
    const next = [...edits];
    if (editIndex === undefined) {
      if (edit !== undefined) next.push(edit);
    } else if (edit === undefined) {
      next.splice(editIndex, 1);
    } else {
      next[editIndex] = edit;
    }
    setTarget(null);
    onChange(next);
  }

  const kindName = (kind: string) => {
    const knownKind = kinds.find((value) => value === kind);
    return knownKind === undefined ? kind : message(knownKind);
  };
  const languageName = (language: string) => {
    if (!language) return message('unspecified');
    if (!/^[a-z]{2,3}$/i.test(language)) return language;
    const name = displayNames.of(language);
    return name ? `${name} (${language})` : language;
  };

  return (
    <section aria-labelledby={title} className={classes.panel}>
      <div className={classes.heading}>
        <h3 id={title}>{message('title')}</h3>
        <Button type="button" data-edit-field="lyrics" size="compact-sm" variant="light" leftSection={<IconUpload size={14} />}
          disabled={disabled} onClick={() => setTarget({ mode: 'add' })}
        >{message('add')}</Button>
      </div>
      {groups.size === 0 && <p className={classes.muted}>{message('empty')}</p>}
      {target !== null && target.mode === 'add' && (
        <LyricImport target={target} disabled={disabled} onCancel={() => setTarget(null)} onSave={(edit) => update(undefined, edit)} />
      )}
      {[...groups].map(([language, group]) => (
        <div className={classes.group} key={language}>
          <h4>{languageName(language)}</h4>
          <ul className={classes.versions}>
            {group.map(({ key, version, edit, editIndex }) => {
              const removed = edit !== undefined && edit.text == null;
              const added = edit !== undefined && edit.id == null;
              const replaced = edit !== undefined && !removed && !added;
              const kind = removed ? version.kind : edit?.kind ?? version.kind;
              const text = edit?.text ?? version.text;
              const timed = replaced ? timedLine.test(edit.text ?? '') : version.timed;
              const canCopy = version.path != null && !version.editable && Boolean(version.text?.trim());
              const importOpen = target !== null && target.mode !== 'add' && target.version.id === version.id;

              return (
                <li key={key} className={classes.version}>
                  <div className={classes.metadata}>
                    <strong>{kindName(kind)}</strong>
                    <Badge size="sm" variant="light">{message(timed ? 'timed' : 'plain')}</Badge>
                    <Badge size="sm" variant="default">{message(version.path == null ? 'embedded' : 'sidecar')}</Badge>
                    {!version.editable && <Badge size="sm" variant="default">{message('readOnly')}</Badge>}
                    {edit !== undefined && (
                      <Badge size="sm" variant="light" color={removed ? 'red' : undefined}>
                        {message(removed ? 'removed' : added ? 'added' : 'replaced')}
                      </Badge>
                    )}
                  </div>
                  {version.path != null && <p className={classes.path}>{version.path}</p>}
                  <LyricsPreview text={text} />
                  <div className={classes.actions}>
                    {version.editable && !removed && (
                      <Button type="button" size="compact-xs" variant="subtle" disabled={disabled}
                        onClick={() => setTarget({ mode: 'replace', version: { ...version, language, kind, text }, editIndex: added ? editIndex : undefined })}
                      >{message('replace')}</Button>
                    )}
                    {version.editable && !removed && !added && (
                      <Button type="button" size="compact-xs" variant="subtle" color="red" disabled={disabled}
                        onClick={() => update(editIndex, { id: version.id, language: version.language, kind: version.kind })}
                      >{message('remove')}</Button>
                    )}
                    {canCopy && (
                      <Button type="button" size="compact-xs" variant="subtle" disabled={disabled}
                        onClick={() => setTarget({ mode: 'copy', version })}
                      >{message('copy')}</Button>
                    )}
                    {edit !== undefined && (
                      <Button type="button" size="compact-xs" variant="subtle" disabled={disabled}
                        onClick={() => update(editIndex)}
                      >{message('undo')}</Button>
                    )}
                  </div>
                  {importOpen && (
                    <LyricImport key={target.mode} target={target} disabled={disabled} onCancel={() => setTarget(null)}
                      onSave={(change) => update(target.mode === 'copy' ? undefined : editIndex, change)}
                    />
                  )}
                </li>
              );
            })}
          </ul>
        </div>
      ))}
    </section>
  );
}
