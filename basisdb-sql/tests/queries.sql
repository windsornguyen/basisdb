-- Five aggregations over Bluesky events, one per plan in
-- basisdb_columnar::jsonbench::jsonbench_plans().

select data -> 'commit' ->> 'collection' as event, count(*) as count
from bluesky
group by data -> 'commit' ->> 'collection'
order by count desc;

select data -> 'commit' ->> 'collection' as event,
       count(*) as count,
       count(distinct data ->> 'did') as users
from bluesky
where data ->> 'kind' = 'commit'
  and data -> 'commit' ->> 'operation' = 'create'
group by event
order by count desc;

select data -> 'commit' ->> 'collection' as event,
       extract(hour from to_timestamp(cast(data ->> 'time_us' as bigint) / 1000000)) as hour_of_day,
       count(*) as count
from bluesky
where data ->> 'kind' = 'commit'
  and data -> 'commit' ->> 'operation' = 'create'
  and data -> 'commit' ->> 'collection' in
      ('app.bsky.feed.post', 'app.bsky.feed.repost', 'app.bsky.feed.like')
group by event, hour_of_day
order by hour_of_day asc, event asc;

select data ->> 'did' as user_id,
       min(timestamptz 'epoch' + cast(data ->> 'time_us' as bigint) * interval '1 microsecond')
           as first_post_ts
from bluesky
where data ->> 'kind' = 'commit'
  and data -> 'commit' ->> 'operation' = 'create'
  and data -> 'commit' ->> 'collection' = 'app.bsky.feed.post'
group by user_id
order by first_post_ts asc
limit 3;

select data ->> 'did' as user_id,
       extract(epoch from
           max(timestamptz 'epoch' + cast(data ->> 'time_us' as bigint) * interval '1 microsecond')
         - min(timestamptz 'epoch' + cast(data ->> 'time_us' as bigint) * interval '1 microsecond')
       ) * 1000 as activity_span
from bluesky
where data ->> 'kind' = 'commit'
  and data -> 'commit' ->> 'operation' = 'create'
  and data -> 'commit' ->> 'collection' = 'app.bsky.feed.post'
group by user_id
order by activity_span desc
limit 3;
