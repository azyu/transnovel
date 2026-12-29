import { describe, expect, it } from 'vitest';
import {
  buildWatchlistWorkUrl,
  formatWatchlistSiteLabel,
  getKakuyomuWorkId,
  getWatchlistItemKey,
  isWatchlistSupportedSite,
} from './watchlist';

describe('watchlist helpers', () => {
  it('accepts syosetu, nocturne, and kakuyomu as supported sites', () => {
    expect(isWatchlistSupportedSite('syosetu')).toBe(true);
    expect(isWatchlistSupportedSite('nocturne')).toBe(true);
    expect(isWatchlistSupportedSite('kakuyomu')).toBe(true);
    expect(isWatchlistSupportedSite('hameln')).toBe(false);
  });

  it('builds the correct work url for each supported site', () => {
    expect(buildWatchlistWorkUrl('syosetu', 'n3645ly')).toBe('https://ncode.syosetu.com/n3645ly/');
    expect(buildWatchlistWorkUrl('nocturne', 'n7098lz')).toBe('https://novel18.syosetu.com/n7098lz/');
    expect(buildWatchlistWorkUrl('kakuyomu', '822139846571948770')).toBe('https://kakuyomu.jp/works/822139846571948770');
    expect(buildWatchlistWorkUrl('hameln', '1234')).toBeNull();
  });

  it('formats a human-friendly site label and unique item key', () => {
    expect(formatWatchlistSiteLabel('syosetu')).toBe('Syosetu');
    expect(formatWatchlistSiteLabel('nocturne')).toBe('Novel18');
    expect(formatWatchlistSiteLabel('kakuyomu')).toBe('Kakuyomu');
    expect(getWatchlistItemKey({ site: 'kakuyomu', novelId: '822139846571948770' })).toBe(
      'kakuyomu:822139846571948770',
    );
  });

  it.each([
    ['https://kakuyomu.jp/works/42', '42'],
    ['https://kakuyomu.jp/works/421/episodes/42/', '421'],
    ['http://kakuyomu.jp/works/42?from=/works/4#body', '42'],
    [' HTTPS://KAKUYOMU.JP:443/works/42/ ', '42'],
    ['https://kakuyomu.jp/works/42x', null],
    ['https://kakuyomu.jp/users/42', null],
    ['https://kakuyomu.jp.example.com/works/42', null],
    ['https://example.com/?url=https://kakuyomu.jp/works/42', null],
    ['https://kakuyomu.jp/works/42/episodes/1/extra', null],
    ['https://kakuyomu.jp/works/42/reviews', null],
    ['https://kakuyomu.jp/works/42/episodes/1/?ref=list#part', '42'],
    ['not a url', null],
  ])('reads the Kakuyomu work ID of %s', (url, workId) => {
    expect(getKakuyomuWorkId(url)).toBe(workId);
  });
});
